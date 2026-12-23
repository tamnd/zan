// A library for LD_PRELOAD that records the file steps of zan, and that can
// kill zan at one of them. Only the test of `zan upgrade` uses it.
//
// SHIM_LOG gives a file. For each rename, unlink and process start, the
// library adds one line: the time in seconds (CLOCK_MONOTONIC), the number of
// the step, the kind and the paths.
// SHIM_KILL_AT gives a number. The process gets SIGKILL before the step with
// this number. Only a rename or an unlink on the files of the project counts
// as a step: SHIM_ROOT is the path of the project. The build files,
// the lists of the Mathlib cache and the inside of a Git directory do not
// count, because their number changes or is large.
//
// The children of zan do not get the library.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <signal.h>
#include <spawn.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static int log_file = -1;
static long kill_at = -1;
static char root[4096];
static atomic_long steps;

__attribute__((constructor)) static void start(void) {
    const char *path = getenv("SHIM_LOG");
    const char *at = getenv("SHIM_KILL_AT");
    const char *dir = getenv("SHIM_ROOT");
    if (path != NULL)
        log_file = open(path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
    if (at != NULL)
        kill_at = strtol(at, NULL, 10);
    if (dir != NULL)
        snprintf(root, sizeof root, "%s/", dir);
    unsetenv("LD_PRELOAD");
}

static void line(long step, const char *kind, const char *a, const char *b) {
    if (log_file < 0)
        return;
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    char text[8192];
    int len = snprintf(text, sizeof text, "%ld.%06ld\t%ld\t%s\t%s\t%s\n", (long)now.tv_sec,
                       now.tv_nsec / 1000, step, kind, a, b);
    if (len > 0 && (size_t)len < sizeof text && write(log_file, text, (size_t)len) < 0)
        abort();
}

static int counts(const char *path) {
    return path != NULL && root[0] != '\0' && strncmp(path, root, strlen(root)) == 0
        && strstr(path, "/.lake/build/") == NULL
        && strstr(path, "/mathlib-unchecked-") == NULL && strstr(path, "/.git/") == NULL;
}

static void step(const char *kind, const char *a, const char *b) {
    if (!counts(a) && !counts(b))
        return;
    long number = atomic_fetch_add(&steps, 1) + 1;
    line(number, kind, a, b);
    if (number == kill_at)
        kill(getpid(), SIGKILL);
}

int rename(const char *from, const char *to) {
    static int (*real)(const char *, const char *);
    if (real == NULL)
        real = (int (*)(const char *, const char *))dlsym(RTLD_NEXT, "rename");
    step("rename", from, to);
    return real(from, to);
}

int unlink(const char *path) {
    static int (*real)(const char *);
    if (real == NULL)
        real = (int (*)(const char *))dlsym(RTLD_NEXT, "unlink");
    step("unlink", path, "");
    return real(path);
}

int posix_spawnp(pid_t *pid, const char *file, const posix_spawn_file_actions_t *actions,
                 const posix_spawnattr_t *attr, char *const argv[], char *const envp[]) {
    static int (*real)(pid_t *, const char *, const posix_spawn_file_actions_t *,
                       const posix_spawnattr_t *, char *const[], char *const[]);
    if (real == NULL)
        real = (int (*)(pid_t *, const char *, const posix_spawn_file_actions_t *,
                        const posix_spawnattr_t *, char *const[], char *const[]))
            dlsym(RTLD_NEXT, "posix_spawnp");
    char words[1024] = "";
    size_t used = 0;
    for (int i = 0; argv[i] != NULL && used < sizeof words - 1; i++) {
        int n = snprintf(words + used, sizeof words - used, "%s ", argv[i]);
        if (n < 0)
            break;
        used += (size_t)n;
    }
    for (char *c = words; *c != '\0'; c++)
        if (*c == '\n' || *c == '\t')
            *c = ' ';
    line(0, "spawn", file, words);
    return real(pid, file, actions, attr, argv, envp);
}
