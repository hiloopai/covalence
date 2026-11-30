#define _GNU_SOURCE
#include "../include/casfs.h"
#include <endian.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

_Static_assert(sizeof(struct cov_frame) == CASFS_FRAME_SIZE, "frame layout");

static void fail(const char *what) {
    perror(what);
    exit(2);
}

static void remote(uint32_t status) {
    fprintf(stderr, "errno=%u\n", status);
    exit(1);
}

static int connect_peer(const char *path, uid_t *expected) {
    struct sockaddr_un addr = { .sun_family = AF_UNIX };
    if (strlen(path) >= sizeof addr.sun_path) { errno = ENAMETOOLONG; fail(path); }
    strcpy(addr.sun_path, path);
    char *slash = strrchr(addr.sun_path, '/');
    if (slash) *slash = 0;
    struct stat parent;
    if (stat(slash ? (*addr.sun_path ? addr.sun_path : "/") : ".", &parent) < 0) fail("socket directory");
    const char *configured = getenv("CASFS_DAEMON_UID");
    uid_t owner = geteuid();
    if (configured) {
        char *end;
        errno = 0;
        unsigned long uid = strtoul(configured, &end, 10);
        if (configured[0] < '0' || configured[0] > '9' || *end || errno || uid >= UINT32_MAX) {
            errno = EINVAL; fail("CASFS_DAEMON_UID");
        }
        owner = (uid_t)uid;
    }
    if (!S_ISDIR(parent.st_mode) || (parent.st_mode & 022) ||
        (parent.st_uid != owner && (configured || parent.st_uid != 0))) {
        errno = EACCES; fail("untrusted socket directory");
    }
    *expected = parent.st_uid;
    if (slash) *slash = '/';
    int peer = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
    int one = 1;
    if (peer == -1 || setsockopt(peer, SOL_SOCKET, SO_PASSCRED, &one, sizeof one) == -1 ||
        connect(peer, (struct sockaddr *)&addr, sizeof addr) == -1) fail(path);
    struct ucred cred;
    socklen_t len = sizeof cred;
    if (getsockopt(peer, SOL_SOCKET, SO_PEERCRED, &cred, &len) == -1) fail("SO_PEERCRED");
    if (len != sizeof cred || cred.uid != *expected) { errno = EACCES; fail("untrusted listener UID"); }
    return peer;
}

static size_t transact(const char *path, uint32_t cmd, unsigned char *body, size_t size,
                       const int *rights, size_t nrights, int *acquired) {
    uid_t expected;
    int peer = connect_peer(path, &expected);
    uint32_t word = htole32(cmd);
    struct iovec pieces[] = {{&word, sizeof word}, {body, size}};
    union { struct cmsghdr align; char bytes[CMSG_SPACE(2 * sizeof(int)) + CMSG_SPACE(sizeof(struct ucred))]; } control = {0};
    struct msghdr msg = { .msg_iov = pieces, .msg_iovlen = 2 };
    if (nrights) {
        msg.msg_control = control.bytes;
        msg.msg_controllen = CMSG_SPACE(nrights * sizeof(int));
        struct cmsghdr *hdr = CMSG_FIRSTHDR(&msg);
        hdr->cmsg_level = SOL_SOCKET;
        hdr->cmsg_type = SCM_RIGHTS;
        hdr->cmsg_len = CMSG_LEN(nrights * sizeof(int));
        memcpy(CMSG_DATA(hdr), rights, nrights * sizeof(int));
    }
    if (sendmsg(peer, &msg, MSG_NOSIGNAL) != (ssize_t)(sizeof word + size)) fail("sendmsg");
    pieces[1].iov_len = CASFS_MAX_BATCH_BYTES;
    msg.msg_control = control.bytes;
    msg.msg_controllen = sizeof control.bytes;
    ssize_t count = recvmsg(peer, &msg, MSG_CMSG_CLOEXEC);
    if (count < 0) fail("recvmsg");
    close(peer);
    if (count < 4 || msg.msg_flags & (MSG_CTRUNC | MSG_TRUNC)) goto invalid;
    word = le32toh(word);
    int verified = 0, got_fd = -1;
    for (struct cmsghdr *hdr = CMSG_FIRSTHDR(&msg); hdr; hdr = CMSG_NXTHDR(&msg, hdr)) {
        if (hdr->cmsg_level != SOL_SOCKET) goto invalid;
        if (hdr->cmsg_type == SCM_CREDENTIALS && hdr->cmsg_len == CMSG_LEN(sizeof(struct ucred)) && !verified) {
            struct ucred cred;
            memcpy(&cred, CMSG_DATA(hdr), sizeof cred);
            if (cred.uid != expected) goto invalid;
            verified = 1;
        } else if (hdr->cmsg_type == SCM_RIGHTS && hdr->cmsg_len == CMSG_LEN(sizeof(int)) && got_fd < 0) {
            memcpy(&got_fd, CMSG_DATA(hdr), sizeof got_fd);
        } else goto invalid;
    }
    if (!verified) goto invalid;
    if (word) {
        if (word > 4095 || count != 4 || got_fd >= 0) goto invalid;
        remote(word);
    }
    if (acquired) {
        if (count != 4 || got_fd < 0) goto invalid;
        *acquired = got_fd;
    } else if (got_fd >= 0) goto invalid;
    return (size_t)count - 4;
invalid:
    errno = EPROTO;
    fail("malformed reply");
    return 0;
}

static uint32_t command(const char *name) {
    if (!strcmp(name, "GET_INFO")) return CASFS_GET_INFO;
    if (!strcmp(name, "INFO_V2")) return CASFS_INFO_V2;
    if (!strcmp(name, "FORK_V2")) return CASFS_FORK_V2;
    if (!strcmp(name, "SNAPSHOT_V2")) return CASFS_SNAPSHOT_V2;
    if (!strcmp(name, "FORK")) return CASFS_FORK;
    if (!strcmp(name, "APPLY")) return CASFS_APPLY;
    if (!strcmp(name, "SNAPSHOT")) return CASFS_SNAPSHOT;
    if (!strcmp(name, "UNKNOWN")) return _IOWR(0xc7, 255, struct cov_frame);
    if (!strcmp(name, "REGISTER_BATCH")) return CASFS_REGISTER_BATCH;
    if (!strcmp(name, "REGISTER_DIRECTORY")) return CASFS_REGISTER_DIRECTORY;
    char *end;
    errno = 0;
    unsigned long number = strtoul(name, &end, 0);
    if (!errno && *name && !*end && number && number <= UINT32_MAX) return (uint32_t)number;
    errno = EINVAL;
    fail("command");
    return 0;
}

int main(int argc, char **argv) {
    int direct = argc >= 2 && !strcmp(argv[1], "ioctl");
    int via_fd = argc >= 2 && !strcmp(argv[1], "ioctl-fd");
    int packet = argc >= 2 && !strcmp(argv[1], "socket");
    if ((!direct && !via_fd && !packet) || argc < 4 || argc > (packet ? 5 : 4)) {
        fprintf(stderr, "usage: casctl ioctl MOUNT CMD | casctl {ioctl-fd|socket} SOCKET CMD [DESTDIR]\n"
                        "reads binary request on stdin; writes success body on stdout or errno=N on stderr\n");
        return 2;
    }
    uint32_t cmd = command(argv[3]);
    unsigned char body[CASFS_MAX_BATCH_BYTES];
    size_t size = fread(body, 1, sizeof body, stdin);
    if (ferror(stdin)) fail("stdin");
    if (size == sizeof body && getchar() != EOF) { errno = EMSGSIZE; fail("stdin"); }
    int fds[2];
    if (direct) {
        fds[0] = open(argv[2], O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
        if (fds[0] < 0) fail(argv[2]);
    } else {
        transact(argv[2], CASFS_ACQUIRE_ROOT, body, 0, NULL, 0, &fds[0]);
    }
    if (packet) {
        if (argc == 5) {
            fds[1] = open(argv[4], O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
            if (fds[1] < 0) fail(argv[4]);
        }
        size = transact(argv[2], cmd, body, size, fds, argc == 5 ? 2 : 1, NULL);
        if (_IOC_TYPE(cmd) == 0xc7 && size != CASFS_FRAME_SIZE) { errno = EPROTO; fail("reply size"); }
    } else {
        if (_IOC_TYPE(cmd) != 0xc7 || _IOC_SIZE(cmd) != CASFS_FRAME_SIZE || size != CASFS_FRAME_SIZE) {
            errno = EINVAL; fail("ioctl frame size/type");
        }
        if (ioctl(fds[0], cmd, body) == -1) remote((uint32_t)errno);
    }
    if (fwrite(body, 1, size, stdout) != size || fflush(stdout) == EOF) fail("stdout");
    return 0;
}
