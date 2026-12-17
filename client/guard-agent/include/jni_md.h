/*
 * JNI base types — объединённая версия jni_md.h для кросс-компиляции
 * (win32/linux/mac). Источник: jni_md.h из OpenJDK. Заголовки JNI/JVMTI
 * заморожены спецификацией — вендорятся, чтобы сборка не требовала JDK.
 */
#ifndef _JAVASOFT_JNI_MD_H_
#define _JAVASOFT_JNI_MD_H_

#ifndef __has_attribute
#define __has_attribute(x) 0
#endif

#if defined(_WIN32)
#define JNIEXPORT __declspec(dllexport)
#define JNIIMPORT __declspec(dllimport)
#define JNICALL __stdcall
typedef signed __int64 jlong;
#else
#define JNIEXPORT __attribute__((visibility("default")))
#define JNIIMPORT
#define JNICALL
typedef long jlong;
#endif

typedef int jint;
typedef signed char jbyte;

#endif /* _JAVASOFT_JNI_MD_H_ */
