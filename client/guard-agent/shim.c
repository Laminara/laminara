/* Временный shim для локальной отладки агента без лаунчера:
 * экспортирует Agent_OnLoad/Agent_OnUnload и зовёт внутренние функции. */
#include "jni.h"

jint laminara_agent_onload(JavaVM *vm, char *options);
void laminara_agent_onunload(JavaVM *vm);

__declspec(dllexport) jint JNICALL
Agent_OnLoad(JavaVM *vm, char *options, void *reserved) {
    (void) reserved;
    return laminara_agent_onload(vm, options);
}

__declspec(dllexport) void JNICALL
Agent_OnUnload(JavaVM *vm) {
    laminara_agent_onunload(vm);
}
