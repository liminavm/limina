// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

// Fill a small volume through a sparse file, as a guest's disk does, then make room again.
// write <file> <bytes per write> <full sync every n writes, 0 never> <file to delete for room>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define MIB (1 << 20)
static char block[MIB];

static const char *full_sync(int fd) {
    return fcntl(fd, F_FULLFSYNC) ? strerror(errno) : "ok";
}

static const char *put(int fd, int size, long i) {
    memset(block, 1 + i % 250, size);
    return pwrite(fd, block, size, i * (long)size) == size ? "ok" : strerror(errno);
}

int main(int argc, char **argv) {
    if (argc != 5) return 2;
    int size = atoi(argv[2]), every = atoi(argv[3]);
    int fd = open(argv[1], O_RDWR | O_CREAT, 0600);
    ftruncate(fd, 1LL << 30);
    long ok = 0;
    for (; ok < (1L << 30) / size; ok++) {
        const char *said = put(fd, size, ok);
        if (strcmp(said, "ok")) {
            printf("write %ld: %s\n", ok, said);
            break;
        }
        if (every && ok % every == every - 1 && fcntl(fd, F_FULLFSYNC)) {
            printf("sync after write %ld: %s\n", ok, strerror(errno));
            break;
        }
    }
    printf("accepted %ld x %d = %ld MiB\n", ok, size, ok * size / MIB);
    for (int k = 0; k < 3; k++) {
        const char *plain = fsync(fd) ? strerror(errno) : "ok";
        printf("try %d: fsync %s, full sync %s\n", k, plain, full_sync(fd));
    }
    printf("overwrite of block 0: %s", put(fd, size, 0));
    printf(", full sync %s\n", full_sync(fd));
    unlink(argv[4]);
    sync();
    sleep(1);
    printf("room again: write %s", put(fd, size, ok));
    printf(", full sync %s\n", full_sync(fd));
    return 0;
}
