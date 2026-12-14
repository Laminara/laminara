/*
 * Laminara Guard — JVMTI-сторож 4-го уровня защиты.
 *
 * Контроль источника каждого класса, загружаемого игровым JVM.
 * Политика доверия — по источнику и происхождению загрузчика, БЕЗ
 * списка конкретных модлоадеров: работает с любым лоадером, включая
 * те, что появятся позже.
 *
 *   1. Класс с ProtectionDomain, чей CodeSource указывает на файл из
 *      списка, переданного лаунчером (файлы подписанного манифеста,
 *      проверенные при установке и liveVerify) — доверен. Экземпляр
 *      загрузчика помечается JVMTI-тегом как доверенный.
 *   2. Сгенерированный класс (ProtectionDomain == NULL) от загрузчика
 *      с доверенным тегом (TransformingClassLoader, Knot, синтетика
 *      миксинов и пр.) — доверен.
 *   3. Класс из byte[] немаркированного загрузчика или из файла вне
 *      манифеста — инцидент: репорт лаунчеру. Кик решает сервер.
 *
 * Bootstrap-классы (loader == NULL) доверены: JDK-имидж доставляется
 * и контролируется самим лаунчером.
 *
 * Режим observe (v1) — только репорты; кик решает сервер по репортам.
 *
 * Транспорт: TCP 127.0.0.1:<порт>, порт приходит в опциях агента.
 *   launcher -> agent: "MODE <режим>", "F <файл>" (повтор), "GO"
 *   agent -> launcher: "HELLO <версия>",
 *                      "EV suspect <loader> <class> <reason>"
 *
 * До handshake ("GO") классы с ProtectionDomain считаются доверенными:
 * окно старта JVM, файлы уже проверены манифестом при установке и
 * liveVerify во время игры; инцидент до handshake невозможен через
 * командную строку, которую собирает лаунчер.
 */

#include <jvmti.h>
#include <jni.h>

#include <ctype.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
/* winsock2.h ДО windows.h: иначе mingw ругается на переопределения */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#else
#include <arpa/inet.h>
#include <netinet/in.h>
#include <pthread.h>
#include <sys/socket.h>
#include <unistd.h>
#endif

#define TAG_TRUSTED ((jlong) 0x4C414D47) /* 'LAMG' */

static jvmtiEnv *GUARD_JVMTI = NULL;
static JavaVM *GUARD_VM = NULL;
static volatile int GUARD_HALTED = 0; /* первый инцидент: остальные молчат */

static int GUARD_PORT = 0;
static char GUARD_MODE[16] = "observe";
static volatile int CLASSPATH_RECEIVED = 0;

/* --- сокет --- */
#ifdef _WIN32
static SOCKET GUARD_SOCK = INVALID_SOCKET;
static int guard_sock_ok(void) { return GUARD_SOCK != INVALID_SOCKET; }
#else
static int GUARD_SOCK = -1;
static int guard_sock_ok(void) { return GUARD_SOCK >= 0; }
#endif

/* --- общий замок на сокет (хук стреляет из многих потоков) --- */
#ifdef _WIN32
static CRITICAL_SECTION GUARD_SEND_LOCK;
static void guard_lock_init(void) { InitializeCriticalSection(&GUARD_SEND_LOCK); }
static void guard_lock(void) { EnterCriticalSection(&GUARD_SEND_LOCK); }
static void guard_unlock(void) { LeaveCriticalSection(&GUARD_SEND_LOCK); }
#else
static pthread_mutex_t GUARD_SEND_LOCK;
static void guard_lock_init(void) { pthread_mutex_init(&GUARD_SEND_LOCK, NULL); }
static void guard_lock(void) { pthread_mutex_lock(&GUARD_SEND_LOCK); }
static void guard_unlock(void) { pthread_mutex_unlock(&GUARD_SEND_LOCK); }
#endif

/* --- множество доверенных файлов --- */
static char **TRUSTED_FILES = NULL;
static int TRUSTED_COUNT = 0;
static int TRUSTED_CAP = 0;
#ifdef _WIN32
static CRITICAL_SECTION TRUSTED_LOCK;
#else
static pthread_mutex_t TRUSTED_LOCK;
#endif
static void trusted_lock_init(void) {
#ifdef _WIN32
    InitializeCriticalSection(&TRUSTED_LOCK);
#else
    pthread_mutex_init(&TRUSTED_LOCK, NULL);
#endif
}

static void guard_trusted_add(const char *path) {
    size_t len = strlen(path);
    char *copy = malloc(len + 1);
    if (copy == NULL) return;
    for (size_t i = 0; i < len; i++) {
        char c = path[i];
        copy[i] = (c == '/' || c == '\\') ? '/' : (char) tolower((unsigned char) c);
    }
    copy[len] = '\0';
#ifdef _WIN32
    EnterCriticalSection(&TRUSTED_LOCK);
#else
    pthread_mutex_lock(&TRUSTED_LOCK);
#endif
    if (TRUSTED_COUNT == TRUSTED_CAP) {
        int cap = TRUSTED_CAP ? TRUSTED_CAP * 2 : 64;
        char **grown = realloc(TRUSTED_FILES, (size_t) cap * sizeof(char *));
        if (grown != NULL) {
            TRUSTED_FILES = grown;
            TRUSTED_CAP = cap;
        }
    }
    if (TRUSTED_COUNT < TRUSTED_CAP) TRUSTED_FILES[TRUSTED_COUNT++] = copy;
    else free(copy);
#ifdef _WIN32
    LeaveCriticalSection(&TRUSTED_LOCK);
#else
    pthread_mutex_unlock(&TRUSTED_LOCK);
#endif
}

static int guard_trusted_contains(const char *path) {
    int found = 0;
#ifdef _WIN32
    EnterCriticalSection(&TRUSTED_LOCK);
#else
    pthread_mutex_lock(&TRUSTED_LOCK);
#endif
    for (int i = 0; i < TRUSTED_COUNT && !found; i++) {
        if (strcmp(TRUSTED_FILES[i], path) == 0) found = 1;
    }
#ifdef _WIN32
    LeaveCriticalSection(&TRUSTED_LOCK);
#else
    pthread_mutex_unlock(&TRUSTED_LOCK);
#endif
    return found;
}

/* --- сокет: отправка строки --- */
static void guard_send_line_locked(const char *line) {
    size_t len = strlen(line);
    size_t sent = 0;
    if (!guard_sock_ok()) return;
    while (sent < len) {
#ifdef _WIN32
        int n = send(GUARD_SOCK, line + sent, (int) (len - sent), 0);
#else
        ssize_t n = write(GUARD_SOCK, line + sent, len - sent);
#endif
        if (n <= 0) return;
        sent += (size_t) n;
    }
    guard_send_line_locked("\n");
}

/* --- читатель команд лаунчера (отдельный поток) --- */
static void guard_reader(void) {
    char buf[4096];
    size_t used = 0;
    for (;;) {
        char chunk[1024];
#ifdef _WIN32
        int n = recv(GUARD_SOCK, chunk, (int) sizeof(chunk), 0);
#else
        ssize_t n = read(GUARD_SOCK, chunk, sizeof(chunk));
#endif
        if (n <= 0) break; /* лаунчер закрыл соединение */
        for (int i = 0; i < n; i++) {
            char c = chunk[i];
            if (c == '\n' || used + 1 >= sizeof(buf)) {
                buf[used] = '\0';
                if (strncmp(buf, "F ", 2) == 0) {
                    guard_trusted_add(buf + 2);
                } else if (strncmp(buf, "GO", 2) == 0) {
                    CLASSPATH_RECEIVED = 1;
                } else if (strncmp(buf, "MODE ", 5) == 0) {
                    strncpy(GUARD_MODE, buf + 5, sizeof(GUARD_MODE) - 1);
                    GUARD_MODE[sizeof(GUARD_MODE) - 1] = '\0';
                }
                used = 0;
            } else {
                buf[used++] = c;
            }
        }
    }
}

#ifdef _WIN32
static DWORD WINAPI guard_reader_thread(LPVOID arg) {
    (void) arg;
    guard_reader();
    return 0;
}
static void guard_spawn_reader(void) {
    HANDLE t = CreateThread(NULL, 0, guard_reader_thread, NULL, 0, NULL);
    if (t != NULL) CloseHandle(t);
}
#else
static void *guard_reader_thread(void *arg) {
    (void) arg;
    guard_reader();
    return NULL;
}
static void guard_spawn_reader(void) {
    pthread_t t;
    if (pthread_create(&t, NULL, guard_reader_thread, NULL) == 0) pthread_detach(t);
}
#endif

static void guard_connect(void) {
    int attempts;
    for (attempts = 0; attempts < 30; attempts++) {
        struct sockaddr_in addr;
#ifdef _WIN32
        SOCKET s = socket(AF_INET, SOCK_STREAM, 0);
        if (s != INVALID_SOCKET) {
#else
        int s = socket(AF_INET, SOCK_STREAM, 0);
        if (s >= 0) {
#endif
            memset(&addr, 0, sizeof(addr));
            addr.sin_family = AF_INET;
            addr.sin_port = htons((unsigned short) GUARD_PORT);
            addr.sin_addr.s_addr = htonl(0x7F000001); /* 127.0.0.1 */
            if (connect(s, (struct sockaddr *) &addr, sizeof(addr)) == 0) {
                GUARD_SOCK = s;
                char hello[64];
                snprintf(hello, sizeof(hello), "HELLO 1.0 mode=%s", GUARD_MODE);
                guard_send_line_locked(hello);
                guard_spawn_reader();
                return;
            }
#ifdef _WIN32
            closesocket(s);
#else
            close(s);
#endif
        }
#ifdef _WIN32
        Sleep(500);
#else
        sleep(1);
#endif
    }
    /* лаунчер не ответил: работаем молча, игру не мешаем */
}

/* Инцидент → репорт в журнал лаунчера; в режиме enforce — сообщение игроку
 * в stderr игры (консоль лаунчера его прокачает, как у liveVerify) и
 * мгновенная остановка процесса (без atexit — иначе JVM дохнет медленно,
 * хук продолжит стрелять, и лаунчер захлебнётся репортами). Решение о бане
 * — сервер, по репорту. */
static void guard_stop(JNIEnv *jni, const char *name, const char *reason) {
    if (GUARD_HALTED) return;
    GUARD_HALTED = 1;

    char line[768];
    snprintf(line, sizeof(line), "EV suspect unknown-loader %s %s",
             name != NULL ? name : "?", reason);
    guard_lock();
    guard_send_line_locked(line);
    guard_unlock();

    if (strcmp(GUARD_MODE, "enforce") != 0) {
        return; /* observe: только репорт */
    }
    if (jni != NULL) {
        fprintf(stderr,
                "ЗАЩИТА ИГРЫ: класс %s (%s) — игра остановлена\n",
                name != NULL ? name : "?", reason);
        fflush(stderr);
    }
#ifdef _WIN32
    TerminateProcess(GetCurrentProcess(), 1);
#else
    _exit(1);
#endif
}

/* --- хук загрузки классов --- */
static void JNICALL
guard_class_hook(jvmtiEnv *jvmti, JNIEnv *jni, jclass class_being_redefined,
                 jobject loader, const char *name, jobject protection_domain,
                 jint class_data_len, const unsigned char *class_data,
                 jint *new_class_data_len, unsigned char **new_class_data) {
    if (GUARD_HALTED) return; /* игра уже останавливается: молчим */
    (void) jvmti;
    (void) class_being_redefined;
    (void) class_data_len;
    (void) class_data;
    if (new_class_data_len != NULL) *new_class_data_len = 0;
    if (new_class_data != NULL) *new_class_data = NULL;

    if (loader == NULL) return; /* bootstrap: JDK-имидж от лаунчера */

    jlong tag = 0;
    if ((*GUARD_JVMTI)->GetTag(GUARD_JVMTI, loader, &tag) == JVMTI_ERROR_NONE
        && tag == TAG_TRUSTED) {
        return; /* загрузчик уже помечен доверенным */
    }

    if (protection_domain != NULL) {
        /* класс из файла: CodeSource должен указывать в манифест */
        if (!CLASSPATH_RECEIVED) {
            /* handshake не прошёл: доверяем диску (манифест+liveVerify),
             * помечаем загрузчик, чтобы синтетика миксинов не шумела */
            (*GUARD_JVMTI)->SetTag(GUARD_JVMTI, loader, TAG_TRUSTED);
            return;
        }
        if (!jni || !guard_sock_ok()) return;
        if ((*jni)->PushLocalFrame(jni, 16) != 0) return;

        jclass pdClass = (*jni)->GetObjectClass(jni, protection_domain);
        jmethodID midCS = (*jni)->GetMethodID(jni, pdClass, "getCodeSource",
                                              "()Ljava/security/CodeSource;");
        jstring location = NULL;
        if (midCS != NULL) {
            jobject cs = (*jni)->CallObjectMethod(jni, protection_domain, midCS);
            if (cs != NULL && !(*jni)->ExceptionCheck(jni)) {
                jclass csClass = (*jni)->GetObjectClass(jni, cs);
                jmethodID midLoc = (*jni)->GetMethodID(jni, csClass, "getLocation",
                                                       "()Ljava/net/URL;");
                if (midLoc != NULL) {
                    jobject url = (*jni)->CallObjectMethod(jni, cs, midLoc);
                    if (url != NULL && !(*jni)->ExceptionCheck(jni)) {
                        jclass urlClass = (*jni)->GetObjectClass(jni, url);
                        jmethodID midStr = (*jni)->GetMethodID(jni, urlClass, "toString",
                                                               "()Ljava/lang/String;");
                        if (midStr != NULL) {
                            location = (jstring) (*jni)->CallObjectMethod(jni, url, midStr);
                        }
                    }
                }
            }
            (*jni)->ExceptionClear(jni);
        }
        if (location != NULL) {
            const char *loc = (*jni)->GetStringUTFChars(jni, location, NULL);
            if (loc != NULL) {
                const char *p = loc;
                if (strncmp(p, "file:", 5) == 0) p += 5;
                while (*p == '/') p++;
                char norm[4096];
                size_t n = strlen(p);
                if (n >= sizeof(norm)) n = sizeof(norm) - 1;
                for (size_t i = 0; i < n; i++) {
                    char c = p[i];
                    norm[i] = (c == '/' || c == '\\') ? '/' : (char) tolower((unsigned char) c);
                }
                norm[n] = '\0';
                /* сверка по хвосту: CodeSource абсолютный путь, список
                 * из лаунчера тоже; нормализация слэшей/регистра выше */
                int ok = 0;
                for (int i = 0; i < TRUSTED_COUNT && !ok; i++) {
                    size_t tl = strlen(TRUSTED_FILES[i]);
                    if (n >= tl && strcmp(norm + (n - tl), TRUSTED_FILES[i]) == 0) ok = 1;
                }
                if (ok) {
                    (*GUARD_JVMTI)->SetTag(GUARD_JVMTI, loader, TAG_TRUSTED);
                } else {
                    guard_stop(jni, name, "file-outside-manifest");
                }
                (*jni)->ReleaseStringUTFChars(jni, location, loc);
            }
        }
        (*jni)->PopLocalFrame(jni, NULL);
        return;
    }

    /* ProtectionDomain == NULL: генерированный класс (синтетика миксинов,
     * лямбды, ASM). Доверяем только загрузчикам с тегом доверия. */
    guard_stop(jni, name, "generated-untagged-loader");
}

JNIEXPORT jint JNICALL
Agent_OnLoad(JavaVM *vm, char *options, void *reserved) {
    (void) reserved;
    GUARD_VM = vm;

    if (options != NULL) {
        char *ctx = NULL;
#ifdef _WIN32
        char *tok = strtok_s(options, ",", &ctx);
#else
        char *tok = strtok_r(options, ",", &ctx);
#endif
        while (tok != NULL) {
            if (strncmp(tok, "port=", 5) == 0) {
                GUARD_PORT = atoi(tok + 5);
            } else if (strncmp(tok, "mode=", 5) == 0) {
                strncpy(GUARD_MODE, tok + 5, sizeof(GUARD_MODE) - 1);
                GUARD_MODE[sizeof(GUARD_MODE) - 1] = '\0';
            }
#ifdef _WIN32
            tok = strtok_s(NULL, ",", &ctx);
#else
            tok = strtok_r(NULL, ",", &ctx);
#endif
        }
    }
    if (GUARD_PORT <= 0) return JNI_OK; /* без порта сторож молчит */

    guard_lock_init();
    trusted_lock_init();

#ifdef _WIN32
    WSADATA wsa;
    WSAStartup(MAKEWORD(2, 2), &wsa);
#endif

    if ((*GUARD_VM)->GetEnv(GUARD_VM, (void **) &GUARD_JVMTI, JVMTI_VERSION_1_2) != JNI_OK) {
        return JNI_OK;
    }

    jvmtiCapabilities caps;
    memset(&caps, 0, sizeof(caps));
    caps.can_tag_objects = 1;
    caps.can_generate_all_class_hook_events = 1;
    (*GUARD_JVMTI)->AddCapabilities(GUARD_JVMTI, &caps);

    jvmtiEventCallbacks cb;
    memset(&cb, 0, sizeof(cb));
    cb.ClassFileLoadHook = &guard_class_hook;
    (*GUARD_JVMTI)->SetEventCallbacks(GUARD_JVMTI, &cb, (jint) sizeof(cb));
    (*GUARD_JVMTI)->SetEventNotificationMode(GUARD_JVMTI, JVMTI_ENABLE,
                                            JVMTI_EVENT_CLASS_FILE_LOAD_HOOK, NULL);

    guard_connect(); /* ретраи внутри, игру не блокирует */
    return JNI_OK;
}

JNIEXPORT void JNICALL
Agent_OnUnload(JavaVM *vm) {
    (void) vm;
#ifdef _WIN32
    if (GUARD_SOCK != INVALID_SOCKET) closesocket(GUARD_SOCK);
    WSACleanup();
#else
    if (GUARD_SOCK >= 0) close(GUARD_SOCK);
#endif
}
