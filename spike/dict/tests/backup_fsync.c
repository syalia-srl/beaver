/* Test-only synchronization at Beaver's explicit file and directory fsyncs. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int fsync(int fd) {
    int (*real_fsync)(int) = dlsym(RTLD_NEXT, "fsync");
    const char *root = getenv("C9_SYNC_DIRECTORY");
    const char *point = getenv("C9_SYNC_POINT");
    char proc[64], path[4096], marker[4096], release[4096];
    snprintf(proc, sizeof proc, "/proc/self/fd/%d", fd);
    ssize_t length = readlink(proc, path, sizeof path - 1);
    if (!root || !point || length < 0)
        return real_fsync(fd);
    path[length] = '\0';
    size_t root_length = strlen(root);
    int directory = strcmp(path, root) == 0;
    int staged = strncmp(path, root, root_length) == 0 &&
                 strncmp(path + root_length, "/.beaver-backup-", 16) == 0 &&
                 !strstr(path + root_length, "-journal");
    if (strcmp(point, "directory") == 0 ? !directory : !staged)
        return real_fsync(fd);

    snprintf(marker, sizeof marker, "%s/sync-XXXXXX", root);
    int ready = mkstemp(marker);
    if (ready < 0)
        return -1;
    close(ready);
    snprintf(release, sizeof release, "%s/release", root);
    for (int attempt = 0; access(release, F_OK) != 0; ++attempt) {
        if (attempt == 10000) {
            errno = ETIMEDOUT;
            return -1;
        }
        usleep(1000);
    }
    if (getenv("C9_SYNC_FAIL")) {
        errno = EIO;
        return -1;
    }
    return real_fsync(fd);
}
