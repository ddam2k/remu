#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <pwd.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static void fail(const char *operation) {
    perror(operation);
    exit(1);
}

static void invalid(const char *message) {
    fprintf(stderr, "REMu container: %s\n", message);
    exit(1);
}

static int numeric_id(const char *name, unsigned int *id) {
    if (!*name || name[strspn(name, "0123456789")])
        return 0;
    errno = 0;
    unsigned long number = strtoul(name, NULL, 10);
    if (errno || number >= (uid_t)-1)
        invalid("configured user or group ID is out of range");
    *id = number;
    return 1;
}

static gid_t read_share_gid(void) {
    FILE *input = fopen("/remu-share-gid", "re");
    if (!input) {
        if (errno == ENOENT)
            return (gid_t)-1;
        fail("open shared folder group");
    }
    char group[32];
    if (!fgets(group, sizeof(group), input))
        invalid("missing shared folder group ID");
    fclose(input);
    group[strcspn(group, "\n")] = '\0';
    gid_t gid;
    if (!numeric_id(group, &gid))
        invalid("invalid shared folder group ID");
    return gid;
}

static const char *set_identity(char *user, gid_t share_gid) {
    char *group = strchr(user, ':');
    if (group)
        *group++ = '\0';
    if (!*user)
        user = "0";
    uid_t uid = 0;
    gid_t gid = 0;
    int is_uid = numeric_id(user, &uid);
    const char *home = "/";
    char *account_name = NULL;
    FILE *passwords = fopen("/etc/passwd", "r");
    if (passwords) {
        struct passwd *account;
        while ((account = fgetpwent(passwords))) {
            if (is_uid ? account->pw_uid == uid : !strcmp(account->pw_name, user)) {
                uid = account->pw_uid;
                gid = account->pw_gid;
                home = strdup(account->pw_dir);
                account_name = strdup(account->pw_name);
                if (!home || !account_name)
                    fail("copy passwd entry");
                break;
            }
        }
        fclose(passwords);
    }
    if (!is_uid && !account_name)
        invalid("configured user is missing from /etc/passwd");

    int named_group = group && *group && !numeric_id(group, &gid);
    gid_t supplementary[256];
    size_t count = 0;
    FILE *groups = fopen("/etc/group", "r");
    if (groups) {
        struct group *entry;
        while ((entry = fgetgrent(groups))) {
            if (named_group && !strcmp(entry->gr_name, group)) {
                gid = entry->gr_gid;
                named_group = 0;
            }
            if ((!group || !*group) && account_name && entry->gr_gid != gid) {
                for (char **member = entry->gr_mem; *member; ++member) {
                    if (!strcmp(*member, account_name)) {
                        if (count == sizeof(supplementary) / sizeof(*supplementary))
                            invalid("configured user has too many supplementary groups");
                        supplementary[count++] = entry->gr_gid;
                        break;
                    }
                }
            }
        }
        fclose(groups);
    }
    if (named_group)
        invalid("configured group is missing from /etc/group");
    if (share_gid != (gid_t)-1 && share_gid != gid) {
        size_t index = 0;
        while (index < count && supplementary[index] != share_gid)
            ++index;
        if (index == count) {
            if (count == sizeof(supplementary) / sizeof(*supplementary))
                invalid("configured user has too many supplementary groups");
            supplementary[count++] = share_gid;
        }
    }
    if (setgroups(count, supplementary) || setgid(gid) || setuid(uid))
        fail("set container user and group");
    free(account_name);
    return home;
}

static char *field(char **current, const char *end) {
    char *start = *current;
    char *separator = memchr(start, '\0', end - start);
    if (!separator)
        invalid("truncated process configuration");
    *current = separator + 1;
    return start;
}

static size_t read_config(int fd, char *data, size_t size) {
    struct stat metadata;
    if (fstat(fd, &metadata))
        fail("stat container process configuration");
    if (!S_ISREG(metadata.st_mode) || metadata.st_size <= 0 || metadata.st_size > (off_t)size)
        invalid("invalid process configuration size");
    FILE *stream = fdopen(fd, "r");
    if (!stream || fread(data, 1, metadata.st_size, stream) != (size_t)metadata.st_size)
        fail("read container process configuration");
    fclose(stream);
    return metadata.st_size;
}

static void set_default_environment(const char *home) {
    if (setenv("HOME", *home ? home : "/", 0) ||
        setenv("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", 0) ||
        setenv("HOSTNAME", "remu-container", 0))
        fail("set default container environment");
}

int main(void) {
    char config[65536], environment[65536], startup[65536];
    int dxg = access("/remu_dxg.ko", F_OK) == 0;
    gid_t share_gid = read_share_gid();
    int flags = O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC;
    int env_fd = open("/remu-container-env", flags);
    if (env_fd < 0 && errno != ENOENT)
        fail("open VM container environment");
    size_t env_size = env_fd < 0 ? 0 : read_config(env_fd, environment, sizeof(environment));
    int startup_fd = open("/remu-container-autostart", flags);
    if (startup_fd < 0 && errno != ENOENT)
        fail("open VM autostart configuration");
    size_t startup_size = startup_fd < 0 ? 0 : read_config(startup_fd, startup, sizeof(startup));
    if (startup_size && startup[0] == 0)
        return 0;
    if (startup_size && startup[0] != 1)
        invalid("invalid VM autostart configuration");
    if (chroot("/guest") || chdir("/"))
        fail("enter container root");
    int fd = open("/.remu-container/config", flags);
    if (fd < 0)
        fail("open container process configuration");

    char *current = config;
    const char *end = config + read_config(fd, config, sizeof(config));
    char *user = field(&current, end);
    const char *workdir = field(&current, end);
    const char *home = set_identity(user, share_gid);
    if (chdir(workdir))
        fail("enter configured working directory");
    if (clearenv())
        fail("clear initramfs environment");
    if (env_size)
        set_default_environment(home);
    for (char *env; *(env = field(&current, end));) {
        if (env_size) {
            char *separator = strchr(env, '=');
            if (!separator)
                invalid("invalid image environment variable");
            *separator = '\0';
            if (unsetenv(env))
                fail("remove image environment variable");
        } else if (putenv(env)) {
            fail("set container environment");
        }
    }
    if (env_size) {
        char *entry = environment;
        const char *env_end = environment + env_size;
        for (char *env; *(env = field(&entry, env_end));) {
            if (putenv(env))
                fail("set VM container environment");
        }
    } else {
        set_default_environment(home);
    }
    if (dxg) {
        const char *existing = getenv("LD_LIBRARY_PATH");
        char *library_path;
        if (asprintf(&library_path, "/usr/lib/wsl/lib%s%s",
                    existing && *existing ? ":" : "", existing ? existing : "") < 0)
            fail("allocate GPU library path");
        if (setenv("LD_LIBRARY_PATH", library_path, 1))
            fail("set GPU library path");
        free(library_path);
    }

    if (startup_size) {
        current = startup + 1;
        end = startup + startup_size;
    }
    char **argv = calloc((end - current) + 1, sizeof(*argv));
    if (!argv)
        fail("allocate container arguments");
    size_t count = 0;
    while (current != end)
        argv[count++] = field(&current, end);
    if (!count || !**argv)
        invalid("missing entrypoint or command");
    execvp(argv[0], argv);
    fail(argv[0]);
}
