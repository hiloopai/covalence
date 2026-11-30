/* Standalone Linux example. Only casfs.h and the public socket contract are used. */
#define _GNU_SOURCE
#include "casfs.h"

#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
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

struct target { const char *socket; int root; int ioctl; };

static void invalid(const char *what) {
    fprintf(stderr, "%s\n", what);
    exit(2);
}

static void system_error(const char *what) {
    perror(what);
    exit(2);
}

static void failed(int error) {
    fprintf(stderr, "errno=%d\n", error);
    exit(1);
}

static uint64_t get(const uint8_t *p, size_t n) {
    uint64_t x = 0;
    for (size_t i = 0; i < n; i++) x |= (uint64_t)p[i] << (8 * i);
    return x;
}

static void put(uint8_t *p, size_t n, uint64_t x) {
    for (size_t i = 0; i < n; i++) p[i] = (uint8_t)(x >> (8 * i));
}

static int digit(char c) {
    const char *digits = "0123456789abcdef";
    const char *p = c ? strchr(digits, c) : NULL;
    if (!p) invalid("expected lowercase hexadecimal");
    return (int)(p - digits);
}

static void unhex(uint8_t *out, size_t n, const char *s) {
    if (strlen(s) != 2 * n) invalid("wrong hex length");
    for (size_t i = 0; i < n; i++) out[i] = (uint8_t)(16 * digit(s[2*i]) + digit(s[2*i+1]));
}

static void hex(const char *label, const uint8_t *p, size_t n) {
    printf("%s=", label);
    for (size_t i = 0; i < n; i++) printf("%02x", p[i]);
    putchar('\n');
}

static uint64_t number(const char *s) {
    if (s[0] < '0' || s[0] > '9') invalid("expected unsigned decimal");
    char *end;
    errno = 0;
    unsigned long long x = strtoull(s, &end, 10);
    if (errno || *end) invalid("invalid unsigned decimal");
    return x;
}

static int directory(const char *path) {
    int fd = open(path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) failed(errno);
    return fd;
}

/* Owner of the trusted socket directory, not the socket's client UID. */
static uid_t socket_owner(const char *path) {
    char parent[sizeof(((struct sockaddr_un *)0)->sun_path)];
    size_t n = strlen(path);
    if (path[0] != '/' || n >= sizeof(parent)) invalid("use a short absolute socket path");
    memcpy(parent, path, n + 1);
    char *slash = strrchr(parent, '/');
    slash[slash == parent] = '\0';
    struct stat st;
    if (lstat(parent, &st)) system_error("stat socket directory");
    const char *configured = getenv("CASFS_DAEMON_UID");
    uint64_t owner = configured ? number(configured) : geteuid();
    if (owner >= UINT32_MAX) invalid("invalid CASFS_DAEMON_UID");
    if (!S_ISDIR(st.st_mode) || (st.st_mode & 022) ||
        (st.st_uid != owner && (configured || st.st_uid != 0)))
        invalid("untrusted socket directory");
    return st.st_uid;
}

/* Return the wire errno; malformed envelopes are client errors. */
static int exchange(const char *path, uint32_t command, const void *body, size_t len,
                    const int *fds, size_t count, void *out, size_t expected, int *right) {
    uid_t owner = socket_owner(path);
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    memcpy(addr.sun_path, path, strlen(path) + 1);
    int peer = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
    if (peer < 0) system_error("socket");
    struct timeval timeout = {.tv_sec = 120};
    if (setsockopt(peer, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) ||
        setsockopt(peer, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)))
        system_error("socket timeout");
    if (connect(peer, (struct sockaddr *)&addr, sizeof(addr))) {
        int error = errno;
        close(peer);
        return error;
    }
    struct ucred cred;
    socklen_t clen = sizeof(cred);
    if (getsockopt(peer, SOL_SOCKET, SO_PEERCRED, &cred, &clen) ||
        clen != sizeof(cred) || cred.uid != owner) invalid("untrusted listener UID");

    uint8_t prefix[4];
    put(prefix, sizeof(prefix), command);
    struct iovec tx[] = {{prefix, sizeof(prefix)}, {(void *)body, len}};
    union { struct cmsghdr align; char bytes[CMSG_SPACE(2 * sizeof(int))]; } ancillary;
    struct msghdr msg = {.msg_iov = tx, .msg_iovlen = len ? 2 : 1};
    if (count) {
        msg.msg_control = ancillary.bytes;
        msg.msg_controllen = CMSG_SPACE(count * sizeof(int));
        memset(ancillary.bytes, 0, sizeof(ancillary.bytes));
        struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
        c->cmsg_len = CMSG_LEN(count * sizeof(int));
        c->cmsg_level = SOL_SOCKET;
        c->cmsg_type = SCM_RIGHTS;
        memcpy(CMSG_DATA(c), fds, count * sizeof(int));
    }
    if (sendmsg(peer, &msg, MSG_NOSIGNAL) != (ssize_t)(4 + len)) system_error("sendmsg");

    uint8_t reply[4 + CASFS_FRAME_SIZE];
    struct iovec rx = {reply, sizeof(reply)};
    msg = (struct msghdr){.msg_iov = &rx, .msg_iovlen = 1,
                          .msg_control = ancillary.bytes, .msg_controllen = sizeof(ancillary.bytes)};
    ssize_t received = recvmsg(peer, &msg, MSG_CMSG_CLOEXEC);
    if (received < 0) system_error("recvmsg");
    close(peer);
    int returned = -1, bad_rights = 0;
    for (struct cmsghdr *c = CMSG_FIRSTHDR(&msg); c; c = CMSG_NXTHDR(&msg, c)) {
        if (c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_RIGHTS ||
            c->cmsg_len < CMSG_LEN(0)) {
            bad_rights = 1;
            continue;
        }
        size_t bytes = c->cmsg_len - CMSG_LEN(0);
        if (bytes != sizeof(int)) bad_rights = 1;
        for (size_t i = 0; i + sizeof(int) <= bytes; i += sizeof(int)) {
            int fd;
            memcpy(&fd, CMSG_DATA(c) + i, sizeof(fd));
            if (returned < 0) returned = fd;
            else { close(fd); bad_rights = 1; }
        }
    }
    uint64_t status = received < 4 ? 4096 : get(reply, 4);
    if (bad_rights || (msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC)) || status > 4095 ||
        received != (ssize_t)(4 + (status ? 0 : expected)) ||
        (returned >= 0) != (right != NULL && !status)) {
        if (returned >= 0) close(returned);
        invalid("invalid reply envelope");
    }
    if (!status && right) {
        struct stat st;
        if (fstat(returned, &st) || !S_ISDIR(st.st_mode)) {
            close(returned);
            invalid("expected a directory descriptor");
        }
        *right = returned;
    }
    if (!status && expected) memcpy(out, reply + 4, expected);
    return (int)status;
}

static void check(int error) { if (error) failed(error); }

static int control(struct target t, uint32_t command, uint8_t *frame, size_t len) {
    if (!t.ioctl) return exchange(t.socket, command, frame, len, &t.root, 1,
                                  frame, CASFS_FRAME_SIZE, NULL);
    if (len != CASFS_FRAME_SIZE) invalid("ioctl needs a full userspace buffer");
    return ioctl(t.root, (unsigned long)command, frame) < 0 ? errno : 0;
}

static void init(uint8_t frame[CASFS_FRAME_SIZE], unsigned version, const char *id) {
    memset(frame, 0, CASFS_FRAME_SIZE);
    put(frame + CASFS_H_VERSION, 2, version);
    put(frame + CASFS_H_SIZE, 2, CASFS_FRAME_SIZE);
    if (id) unhex(frame + CASFS_H_REQUEST_ID, 16, id);
}

static void call(struct target t, uint32_t command, uint8_t frame[CASFS_FRAME_SIZE]) {
    uint8_t header[CASFS_H_RESERVED + 8];
    memcpy(header, frame, sizeof(header));
    check(control(t, command, frame, CASFS_FRAME_SIZE));
    if (memcmp(header, frame, sizeof(header))) invalid("reply did not echo the request header");
}

static size_t slot(const uint8_t *p, int required) {
    size_t n = *p;
    if (n >= CASFS_CID_SLOT || (required && !n)) invalid("invalid slot length");
    for (size_t i = 1 + n; i < CASFS_CID_SLOT; i++) if (p[i]) invalid("nonzero slot padding");
    return n;
}

static void cid(const char *name, const uint8_t *p, int required) {
    size_t n = slot(p, required);
    if (!required && n) invalid("expected an absent CID slot");
    if (n) hex(name, p + 1, n);
}

static void profile(const uint8_t *p) {
    size_t n = slot(p, 1);
    for (size_t i = 1; i <= n; i++) if (p[i] < 33 || p[i] > 126) invalid("invalid profile ID");
    printf("profile=%.*s\n", (int)n, (const char *)p + 1);
}

static unsigned info(struct target t, uint8_t f[CASFS_FRAME_SIZE], int fallback) {
    uint8_t header[32];
    init(f, CASFS_VERSION_V2, NULL);
    memcpy(header, f, sizeof(header));
    int e = control(t, CASFS_INFO_V2, f, CASFS_FRAME_SIZE);
    if (e == ENOTTY && fallback) {
        init(f, CASFS_VERSION, NULL);
        call(t, CASFS_GET_INFO, f);
        return CASFS_VERSION;
    }
    check(e);
    if (memcmp(header, f, sizeof(header))) invalid("invalid INFO header");
    return CASFS_VERSION_V2;
}

static void save(const void *p, size_t n) {
    if (fwrite(p, 1, n, stdout) != n || fflush(stdout)) system_error("write stdout");
}

static size_t load(uint8_t *p, size_t capacity) {
    size_t n = fread(p, 1, capacity, stdin);
    if (ferror(stdin)) system_error("read stdin");
    if (n == capacity) invalid("input too large");
    return n;
}

static void inspect(const uint8_t *f) {
    unsigned version = (unsigned)get(f + CASFS_H_VERSION, 2);
    unsigned basis = (unsigned)get(f + CASFS_SNAP_BASIS, 4);
    unsigned durability = (unsigned)get(f + CASFS_SNAP_DURABILITY, 4);
    if ((version != CASFS_VERSION && version != CASFS_VERSION_V2) ||
        get(f + CASFS_H_SIZE, 2) != CASFS_FRAME_SIZE || get(f + CASFS_H_FLAGS, 4) ||
        get(f + CASFS_H_RESERVED, 8) || basis < CASFS_ORIGIN || basis > CASFS_BOTH ||
        durability > CASFS_HOSTED) invalid("not a snapshot receipt");
    hex("request", f + CASFS_H_REQUEST_ID, 16);
    profile(f + CASFS_SNAP_PROFILE_ID);
    uint64_t state = get(f + CASFS_SNAP_STATE, 4);
    if (state == CASFS_PENDING) {
        for (size_t i = CASFS_SNAP_TREE; i < CASFS_SNAP_VERSION; i++)
            if (f[i]) invalid("pending reply has CID bytes");
        printf("state=pending\ncut=%" PRIu64 "\nretry_before=%" PRIu64 "\n",
               get(f + CASFS_SNAP_PENDING_CUT, 8), get(f + CASFS_SNAP_EXPIRY, 8));
        return;
    }
    uint64_t previous = get(f + CASFS_SNAP_PREVIOUS_VERSION, 8);
    uint64_t current = get(f + CASFS_SNAP_VERSION, 8);
    if (state != CASFS_SEALED || current <= previous ||
        get(f + CASFS_SNAP_ACHIEVED, 4) != durability) invalid("invalid sealed receipt");
    printf("state=sealed\ndurability=%u\ncut=%" PRIu64 "\nprevious_version=%" PRIu64
           "\nversion=%" PRIu64 "\n", durability, get(f + CASFS_SNAP_CUT, 8), previous, current);
    cid("tree", f + CASFS_SNAP_TREE, 1);
    cid("origin_basis", f + CASFS_SNAP_ORIGIN_BASIS, basis & CASFS_ORIGIN);
    cid("origin_delta", f + CASFS_SNAP_ORIGIN_DELTA, basis & CASFS_ORIGIN);
    cid("previous_basis", f + CASFS_SNAP_PREV_BASIS, basis & CASFS_PREVIOUS);
    cid("previous_delta", f + CASFS_SNAP_PREV_DELTA, basis & CASFS_PREVIOUS);
    switch (get(f + CASFS_SNAP_RETENTION, 4)) {
    case 1: hex("pin", f + CASFS_SNAP_RETAINED_BY, 16); break;
    case 2: printf("lease=%" PRIu64 "\n", get(f + CASFS_SNAP_RETAINED_BY, 8)); break;
    default: invalid("invalid retention class");
    }
}

static void usage(void) {
    invalid("usage: casfs-client inspect < receipt\n"
            "       casfs-client socket SOCKET OP [ARGS]\n"
            "       casfs-client ioctl ROOT SOCKET OP [ARGS]\n"
            "  map | info\n"
            "  fork ID DEST (tree CID_HEX | receipt ID | current)\n"
            "  apply ID REV < batch\n"
            "  snapshot ID (local|hosted) > receipt\n"
            "  unmount CHILD_ID\n"
            "  raw COMMAND [ROOT_OVERRIDE] < frame\n"
            "  register < batch");
}

int main(int argc, char **argv) {
    uint8_t f[CASFS_MAX_BATCH_BYTES + 2];
    if (argc == 2 && !strcmp(argv[1], "inspect")) {
        if (load(f, CASFS_FRAME_SIZE + 1) != CASFS_FRAME_SIZE) invalid("wrong receipt length");
        inspect(f);
        return 0;
    }
    struct target t = {.root = -1};
    if (argc < 4) usage();
    int offset;
    if (!strcmp(argv[1], "ioctl") && argc >= 5) {
        t.ioctl = 1;
        t.root = directory(argv[2]);
        t.socket = argv[3];
        offset = 4;
    } else if (!strcmp(argv[1], "socket")) {
        t.socket = argv[2];
        offset = 3;
    } else {
        usage();
        return 2;
    }
    argv += offset;
    argc -= offset;
    const char *op = argv[0];
    if (!t.ioctl && !strcmp(op, "raw") && argc == 3) t.root = directory(argv[2]);
    if (t.root < 0) check(exchange(t.socket, CASFS_ACQUIRE_ROOT, NULL, 0, NULL, 0, NULL, 0, &t.root));

    if ((!strcmp(op, "map") || !strcmp(op, "info")) && argc == 1) {
        unsigned v = info(t, f, 1);
        printf("abi=%u\nmode=%" PRIu64 "\nrevision=%" PRIu64 "\ncaps=%" PRIu64 "\n",
               v, get(f + CASFS_INFO_MODE, 4), get(f + CASFS_INFO_REV, 8), get(f + CASFS_INFO_CAPS, 8));
        if (v == CASFS_VERSION_V2) {
            hex("workspace", f + CASFS_INFO_V2_WORKSPACE, 16);
            printf("retry_seconds=%" PRIu64 "\n", get(f + CASFS_INFO_V2_RETRY_SECS, 8));
        } else hex("workspace_v1_le", f + CASFS_INFO_WORKSPACE, 8);
        profile(f + CASFS_INFO_PROFILE_ID);
        cid("origin", f + CASFS_INFO_ORIGIN, 1);
    } else if (!strcmp(op, "fork") && (argc == 4 || argc == 5)) {
        uint8_t handle[8];
        init(f, CASFS_VERSION_V2, argv[1]);
        if (!strcmp(argv[3], "tree") && argc == 5) {
            size_t n = strlen(argv[4]) / 2;
            if (!n || n >= CASFS_CID_SLOT) invalid("wrong CID length");
            f[CASFS_FORK_ROOT] = (uint8_t)n;
            unhex(f + CASFS_FORK_ROOT + 1, n, argv[4]);
        } else if (!strcmp(argv[3], "receipt") && argc == 5) {
            put(f + CASFS_FORK_AT, 4, 1);
            unhex(f + CASFS_FORK_RECEIPT, 16, argv[4]);
        } else if (!strcmp(argv[3], "current") && argc == 4) {
            put(f + CASFS_FORK_AT, 4, CASFS_FORK_CURRENT);
        } else usage();
        int dest = directory(argv[2]);
        const int fds[] = {t.root, dest};
        int e = exchange(t.socket, CASFS_REGISTER_DIRECTORY, NULL, 0, fds, 2, handle, sizeof(handle), NULL);
        close(dest);
        check(e);
        memcpy(f + CASFS_FORK_DEST, handle, sizeof(handle));
        call(t, CASFS_FORK_V2, f);
        int child;
        check(exchange(t.socket, CASFS_REDEEM_CHILD, f + CASFS_FORK_V2_TICKET, 8,
                       &t.root, 1, NULL, 0, &child));
        close(child);
        hex("child", f + CASFS_FORK_V2_WORKSPACE, 16);
    } else if ((!strcmp(op, "register") && argc == 1) || (!strcmp(op, "apply") && argc == 3)) {
        uint8_t handle[8];
        size_t n = load(f, sizeof(f));
        check(exchange(t.socket, CASFS_REGISTER_BATCH, f, n, &t.root, 1, handle, sizeof(handle), NULL));
        if (argc == 1) save(handle, sizeof(handle));
        else {
            init(f, CASFS_VERSION, argv[1]);
            put(f + CASFS_APPLY_EXPECT, 8, number(argv[2]));
            memcpy(f + CASFS_APPLY_BATCH, handle, sizeof(handle));
            call(t, CASFS_APPLY, f);
            printf("revision=%" PRIu64 "\n", get(f + CASFS_APPLY_REV, 8));
        }
    } else if (!strcmp(op, "snapshot") && argc == 3) {
        init(f, CASFS_VERSION_V2, argv[1]);
        put(f + CASFS_SNAP_BASIS, 4, CASFS_BOTH);
        if (!strcmp(argv[2], "hosted")) put(f + CASFS_SNAP_DURABILITY, 4, CASFS_HOSTED);
        else if (!strcmp(argv[2], "local")) put(f + CASFS_SNAP_DURABILITY, 4, CASFS_LOCAL);
        else usage();
        call(t, CASFS_SNAPSHOT_V2, f);
        save(f, CASFS_FRAME_SIZE);
    } else if (!strcmp(op, "unmount") && argc == 2) {
        unhex(f, 16, argv[1]);
        check(exchange(t.socket, CASFS_RELEASE_CHILD, f, 16, &t.root, 1, NULL, 0, NULL));
    } else if (!strcmp(op, "raw") && (argc == 2 || (!t.ioctl && argc == 3))) {
        uint64_t command = number(argv[1]);
        if (command > UINT32_MAX) invalid("command too large");
        size_t n = load(f, sizeof(f));
        check(control(t, (uint32_t)command, f, n));
        save(f, CASFS_FRAME_SIZE);
    } else usage();
    close(t.root);
    return fflush(stdout) == EOF ? 2 : 0;
}
