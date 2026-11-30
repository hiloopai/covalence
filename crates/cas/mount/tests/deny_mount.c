#include <errno.h>
#include <stdio.h>
#include <sys/mount.h>

int mount(const char *source, const char *target, const char *type,
          unsigned long flags, const void *data) {
    (void)source; (void)type; (void)flags; (void)data;
    fprintf(stderr, "denied direct mount: %s\n", target);
    errno = EPERM;
    return -1;
}

int umount2(const char *target, int flags) {
    (void)flags;
    fprintf(stderr, "denied direct unmount: %s\n", target);
    errno = EPERM;
    return -1;
}
