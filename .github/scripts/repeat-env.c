/*
 * Start a few commands in turns, many times, and print the wall time and the
 * peak resident set of each run (spec 13, the `lake env` row of 19.3).
 *
 * The bench of `lake env true` needs the peak resident set of the proxy. On
 * Linux a child starts with the peak resident set of the process that starts
 * it, so a Python loop (about 10 MB) hides a small peak. This program is
 * small (about 1 MB), so the peak of each run is the peak of the command.
 *
 * Usage:
 *
 *     repeat-env RUNS WARMUP -- LABEL PATH [ARG]... [-- LABEL PATH [ARG]...]...
 *
 * Each round runs each command once; the first command of a round moves by
 * one each round, so that no command always runs first. The first WARMUP
 * rounds are not printed. stdout of each command goes to /dev/null. Each
 * printed line is `LABEL WALL_NS MAXRSS_KB EXIT`, separated by tabs. The
 * program exits 1 on a failed spawn or a nonzero exit.
 */
#define _GNU_SOURCE
#include <fcntl.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>

extern char **environ;

#define MAX_COMMANDS 8

static long long now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

int main(int argc, char **argv) {
    if (argc < 5 || strcmp(argv[3], "--") != 0) {
        fprintf(stderr, "usage: repeat-env RUNS WARMUP -- LABEL PATH [ARG]... [-- ...]\n");
        return 2;
    }
    long runs = strtol(argv[1], NULL, 10);
    long warmup = strtol(argv[2], NULL, 10);
    if (runs < 1 || warmup < 0) {
        fprintf(stderr, "repeat-env: bad RUNS or WARMUP\n");
        return 2;
    }

    char *labels[MAX_COMMANDS];
    char **commands[MAX_COMMANDS];
    int count = 0;
    for (int i = 3; i < argc; i++) {
        if (strcmp(argv[i], "--") != 0) {
            continue;
        }
        argv[i] = NULL;
        if (i + 2 >= argc || strcmp(argv[i + 1], "--") == 0 || strcmp(argv[i + 2], "--") == 0) {
            fprintf(stderr, "repeat-env: each command needs a label and a path\n");
            return 2;
        }
        if (count == MAX_COMMANDS) {
            fprintf(stderr, "repeat-env: too many commands\n");
            return 2;
        }
        labels[count] = argv[i + 1];
        commands[count] = &argv[i + 2];
        count++;
    }

    posix_spawn_file_actions_t actions;
    posix_spawn_file_actions_init(&actions);
    posix_spawn_file_actions_addopen(&actions, 1, "/dev/null", O_WRONLY, 0);

    int failed = 0;
    for (long round = 0; round < warmup + runs; round++) {
        for (int k = 0; k < count; k++) {
            int c = (int)((round + k) % count);
            pid_t pid;
            int status;
            struct rusage usage;
            long long start = now_ns();
            int error = posix_spawn(&pid, commands[c][0], &actions, NULL, commands[c], environ);
            if (error != 0) {
                fprintf(stderr, "repeat-env: cannot start %s: %s\n", commands[c][0], strerror(error));
                return 1;
            }
            if (wait4(pid, &status, 0, &usage) != pid) {
                perror("repeat-env: wait4");
                return 1;
            }
            long long wall = now_ns() - start;
            int code = WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
            if (code != 0) {
                failed = 1;
            }
            if (round >= warmup) {
                printf("%s\t%lld\t%ld\t%d\n", labels[c], wall, usage.ru_maxrss, code);
            }
        }
    }
    posix_spawn_file_actions_destroy(&actions);
    return failed;
}
