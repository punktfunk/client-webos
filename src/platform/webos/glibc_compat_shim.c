/* webOS's shipped glibc (~2.12, confirmed via the sysroot's libc.so.6 GLIBC_*
 * version-string set) predates several glibc functions Rust std/punktfunk-core link
 * against unconditionally: getauxval (glibc 2.16), gettid (glibc 2.30), and sendmmsg
 * (glibc 2.14). Each is reimplemented here as a thin wrapper — getauxval via
 * /proc/self/auxv (no raw syscall for it), gettid/sendmmsg via direct syscall(2),
 * which itself predates all of these by a wide margin. webOS 4's fontconfig likewise
 * predates FcPatternGetWithBinding (fontconfig 2.13), which Skia's font manager
 * calls: the wrapper below forwards to the firmware's own where it has one. See
 * build.rs for when this gets compiled in. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <unistd.h>
#include <sys/syscall.h>

unsigned long getauxval(unsigned long type) {
    struct {
        unsigned long a_type;
        unsigned long a_val;
    } aux;
    unsigned long result = 0;

    FILE *f = fopen("/proc/self/auxv", "rb");
    if (!f) {
        return 0;
    }
    while (fread(&aux, sizeof(aux), 1, f) == 1) {
        if (aux.a_type == 0) {
            break; /* AT_NULL terminator */
        }
        if (aux.a_type == type) {
            result = aux.a_val;
            break;
        }
    }
    fclose(f);
    return result;
}

/* Kernel thread id — SYS_gettid is defined in this sysroot's own asm/unistd.h
 * (confirmed: __NR_gettid = 224 on ARM EABI) even though glibc doesn't wrap it yet. */
int gettid(void) {
    return (int) syscall(SYS_gettid);
}

/* Batched sendmsg. We deliberately don't declare the real `struct mmsghdr *` type
 * here (this old sysroot's headers may not define it) — syscall(2) forwards the
 * pointer to the kernel untouched, so the exact C type is irrelevant to correctness;
 * only the calling convention (register order or that this shim never dereferences
 * it) needs to match, and it does. */
int sendmmsg(int sockfd, void *msgvec, unsigned int vlen, int flags) {
    return (int) syscall(SYS_sendmmsg, sockfd, msgvec, vlen, flags);
}

/* fontconfig's types, opaque: this shim only passes the FcValue pointer on. Both
 * enums are int-sized on ARM EABI. FcResultNoMatch and FcValueBindingStrong are 1. */
typedef struct FcPattern FcPattern;
typedef int FcResult;
typedef int FcValueBinding;
typedef FcResult (*FcGetWithBinding)(const FcPattern *, const char *, int, void *, FcValueBinding *);
typedef FcResult (*FcGet)(const FcPattern *, const char *, int, void *);

/* Without the firmware's own, every value reads as strong, so Skia's remove_weak
 * leaves the pattern as it is. Both functions are looked up at run time: pfprobe
 * links this shim and not fontconfig. */
FcResult FcPatternGetWithBinding(const FcPattern *p, const char *object, int id, void *v,
                                 FcValueBinding *b) {
    FcGetWithBinding real = (FcGetWithBinding) dlsym(RTLD_NEXT, "FcPatternGetWithBinding");
    if (real) {
        return real(p, object, id, v, b);
    }
    FcGet get = (FcGet) dlsym(RTLD_NEXT, "FcPatternGet");
    if (!get) {
        return 1;
    }
    if (b) {
        *b = 1;
    }
    return get(p, object, id, v);
}
