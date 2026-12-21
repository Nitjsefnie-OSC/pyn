// Preloaded into `pyn`: kills the process just before its Nth change under PYN_STOP_ROOT, or Nth changing request.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <unistd.h>

#define REAL(name) static __typeof__(name) *real; if (!real) real = dlsym(RTLD_NEXT, #name)

static int count;

static ssize_t (*raw_write(void))(int, const void *, size_t) {
    static ssize_t (*real)(int, const void *, size_t);
    if (!real) real = dlsym(RTLD_NEXT, "write");
    return real;
}

static void step(const char *what, const char *path) {
    const char *at = getenv("PYN_STOP_AT"), *log = getenv("PYN_STOP_LOG");
    if (!at) return;
    int n = __atomic_add_fetch(&count, 1, __ATOMIC_SEQ_CST);
    if (log) {
        static int (*real_open)(const char *, int, ...);
        if (!real_open) real_open = dlsym(RTLD_NEXT, "open");
        int fd = real_open(log, O_WRONLY | O_APPEND | O_CREAT, 0600);
        if (fd >= 0) {
            char line[PATH_MAX + 64];
            int len = snprintf(line, sizeof line, "%d %s %s\n", n, what, path);
            if (len > 0) raw_write()(fd, line, (size_t)len < sizeof line ? (size_t)len : sizeof line - 1);
            close(fd);
        }
    }
    if (n == atoi(at)) kill(getpid(), SIGKILL);
}

static int fd_path(int fd, char *out, size_t size) {
    char link[64];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, out, size - 1);
    if (n < 0) return 0;
    out[n] = 0;
    return 1;
}

static void change(const char *what, int dirfd, const char *path) {
    const char *root = getenv("PYN_STOP_ROOT");
    char full[PATH_MAX * 2], base[PATH_MAX];
    if (!root || !path) return;
    if (path[0] == '/') snprintf(full, sizeof full, "%s", path);
    else {
        if (dirfd == AT_FDCWD ? !getcwd(base, sizeof base) : !fd_path(dirfd, base, sizeof base)) return;
        snprintf(full, sizeof full, "%s/%s", base, path);
    }
    size_t n = strlen(root);
    // An object is not there until its rename; stopping at each step towards that shows nothing new.
    if (strstr(full, "/store/objects/") && strcmp(what, "rename")) return;
    if (!strncmp(full, root, n) && full[n] == '/') step(what, full + n + 1);
}

static void change_fd(const char *what, int fd) {
    struct stat st;
    char path[PATH_MAX];
    if (getenv("PYN_STOP_AT") && !fstat(fd, &st) && S_ISREG(st.st_mode) && fd_path(fd, path, sizeof path))
        change(what, AT_FDCWD, path);
}

// A request that may change something on the server.
static void request(int fd, const void *buf, size_t len) {
    struct stat st;
    if (!getenv("PYN_STOP_AT") || len < 8 || fstat(fd, &st) || !S_ISSOCK(st.st_mode)) return;
    if (!memcmp(buf, "POST ", 5) || !memcmp(buf, "PUT ", 4) || !memcmp(buf, "PATCH ", 6) || !memcmp(buf, "DELETE ", 7)) {
        const char *end = memchr(buf, '\r', len);
        char line[512];
        snprintf(line, sizeof line, "%.*s", end ? (int)(end - (const char *)buf) : 8, (const char *)buf);
        step("send", line);
    }
}

#define OPEN_AT(name, dirfd, path, flags, call)                        \
    mode_t mode = 0;                                                   \
    if (flags & (O_CREAT | O_TMPFILE)) {                               \
        va_list ap;                                                    \
        va_start(ap, flags);                                           \
        mode = va_arg(ap, mode_t);                                     \
        va_end(ap);                                                    \
    }                                                                  \
    if (flags & (O_CREAT | O_TRUNC)) change("open", dirfd, path);      \
    REAL(name);                                                        \
    return call

int open(const char *path, int flags, ...) { OPEN_AT(open, AT_FDCWD, path, flags, real(path, flags, mode)); }
int open64(const char *path, int flags, ...) { OPEN_AT(open64, AT_FDCWD, path, flags, real(path, flags, mode)); }
int openat(int dir, const char *path, int flags, ...) { OPEN_AT(openat, dir, path, flags, real(dir, path, flags, mode)); }
int openat64(int dir, const char *path, int flags, ...) { OPEN_AT(openat64, dir, path, flags, real(dir, path, flags, mode)); }

ssize_t write(int fd, const void *buf, size_t len) {
    request(fd, buf, len);
    change_fd("write", fd);
    return raw_write()(fd, buf, len);
}
ssize_t writev(int fd, const struct iovec *iov, int n) {
    if (n > 0) request(fd, iov[0].iov_base, iov[0].iov_len);
    change_fd("writev", fd);
    REAL(writev);
    return real(fd, iov, n);
}
ssize_t send(int fd, const void *buf, size_t len, int flags) {
    request(fd, buf, len);
    REAL(send);
    return real(fd, buf, len, flags);
}
ssize_t sendto(int fd, const void *buf, size_t len, int flags, const struct sockaddr *to, socklen_t size) {
    request(fd, buf, len);
    REAL(sendto);
    return real(fd, buf, len, flags, to, size);
}
int ftruncate64(int fd, off64_t len) { change_fd("truncate", fd); REAL(ftruncate64); return real(fd, len); }
int rename(const char *from, const char *to) { change("rename", AT_FDCWD, to); REAL(rename); return real(from, to); }
int renameat(int a, const char *from, int b, const char *to) { change("rename", b, to); REAL(renameat); return real(a, from, b, to); }
int unlink(const char *path) { change("unlink", AT_FDCWD, path); REAL(unlink); return real(path); }
int unlinkat(int dir, const char *path, int flags) { change("unlink", dir, path); REAL(unlinkat); return real(dir, path, flags); }
int rmdir(const char *path) { change("rmdir", AT_FDCWD, path); REAL(rmdir); return real(path); }
int mkdir(const char *path, mode_t mode) { change("mkdir", AT_FDCWD, path); REAL(mkdir); return real(path, mode); }
int symlink(const char *target, const char *path) { change("symlink", AT_FDCWD, path); REAL(symlink); return real(target, path); }
int link(const char *from, const char *to) { change("link", AT_FDCWD, to); REAL(link); return real(from, to); }
int linkat(int a, const char *from, int b, const char *to, int flags) { change("link", b, to); REAL(linkat); return real(a, from, b, to, flags); }
int chmod(const char *path, mode_t mode) { change("chmod", AT_FDCWD, path); REAL(chmod); return real(path, mode); }
int fchmod(int fd, mode_t mode) { change_fd("chmod", fd); REAL(fchmod); return real(fd, mode); }
