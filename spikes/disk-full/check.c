// SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
// Copyright © 2026 Gustavo Noronha Silva

// Count the blocks `write` left that do not hold what it wrote, then delete the file.
// check <file> <bytes per write>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static unsigned char block[1 << 20], want[1 << 20], none[1 << 20];

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    int size = atoi(argv[2]), fd = open(argv[1], O_RDONLY);
    long i = 0, wrong = 0;
    for (; pread(fd, block, size, i * (long)size) == size && memcmp(block, none, size); i++) {
        memset(want, 1 + i % 250, size);
        wrong += memcmp(block, want, size) != 0;
    }
    printf("after a remount: %ld blocks, %ld wrong\n", i, wrong);
    unlink(argv[1]);
    return wrong != 0;
}
