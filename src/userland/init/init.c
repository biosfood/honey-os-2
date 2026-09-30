#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static void wait_for_ready(int events_fd, const char *service_name) {
    char target[64];
    snprintf(target, sizeof(target), "READY %s", service_name);
    char line[128];
    int line_len = 0;
    char c;

    while (read(events_fd, &c, 1) == 1) {
        if (c == '\n') {
            line[line_len] = '\0';
            if (strstr(line, target) != NULL) {
                return;
            }
            line_len = 0;
        } else if (c != '\r' && line_len < (int)sizeof(line) - 1) {
            line[line_len++] = c;
        }
    }
}

static void bootstrap_services(int control_fd, int events_fd) {
    FILE *f = fopen("/etc/services.conf", "r");
    if (!f) {
        return;
    }

    char line[256];
    char block[2048];
    block[0] = '\0';

    char current_service[64];
    current_service[0] = '\0';
    int wait_ready = 0;
    int in_block = 0;

    while (fgets(line, sizeof(line), f)) {
        // Strip trailing whitespace/newlines
        char trimmed[256];
        strncpy(trimmed, line, sizeof(trimmed));
        trimmed[sizeof(trimmed) - 1] = '\0';
        int len = strlen(trimmed);
        while (len > 0 && (trimmed[len - 1] == '\r' || trimmed[len - 1] == '\n' || trimmed[len - 1] == ' ')) {
            trimmed[--len] = '\0';
        }

        if (len == 0) {
            // End of current service block
            if (in_block) {
                strcat(block, "\n\n");
                write(control_fd, block, strlen(block));

                if (wait_ready && current_service[0] != '\0') {
                    wait_for_ready(events_fd, current_service);
                }

                block[0] = '\0';
                current_service[0] = '\0';
                wait_ready = 0;
                in_block = 0;
            }
            continue;
        }

        if (strcmp(trimmed, "START") == 0) {
            if (in_block) {
                strcat(block, "\n\n");
                write(control_fd, block, strlen(block));
                if (wait_ready && current_service[0] != '\0') {
                    wait_for_ready(events_fd, current_service);
                }
                block[0] = '\0';
                current_service[0] = '\0';
                wait_ready = 0;
            }
            in_block = 1;
            strcpy(block, "START\n");
            continue;
        }

        if (in_block) {
            if (current_service[0] == '\0') {
                strncpy(current_service, trimmed, sizeof(current_service) - 1);
            }
            if (strcmp(trimmed, "WAIT_READY=1") == 0 || strcmp(trimmed, "WAIT_READY=true") == 0) {
                wait_ready = 1;
            }
            strcat(block, trimmed);
            strcat(block, "\n");
        }
    }

    if (in_block) {
        strcat(block, "\n\n");
        write(control_fd, block, strlen(block));
        if (wait_ready && current_service[0] != '\0') {
            wait_for_ready(events_fd, current_service);
        }
    }

    fclose(f);
}

int main() {
    // 1. Ensure basic device tree exists
    mkdir("/dev", 0755);
    symlink("/kernel/null", "/dev/null");

    mkdir("/dev/serial", 0755);
    mkfifo("/dev/serial/out", 0666);
    mkfifo("/dev/serial/in", 0666);

    mkdir("/dev/tty1", 0755);
    mkfifo("/dev/tty1/out", 0666);
    mkfifo("/dev/tty1/in", 0666);

    // 5. Connect init's stdin/stdout/stderr to console (/dev/tty1)
    close(STDOUT_FILENO);
    open("/dev/tty1/out", O_WRONLY);

    close(STDIN_FILENO);
    open("/dev/tty1/in", O_RDONLY);

    close(STDERR_FILENO);
    open("/dev/tty1/out", O_WRONLY);

    mkdir("/service", 0755);
    mkfifo("/service/control", 0666);
    mkfifo("/service/events", 0666);

    // 2. Spawn universal service manager (PID 2)
    pid_t pid = fork();
    if (!pid) {
        char *args[] = { "/bin/serviced", NULL };
        execv(args[0], args);
        exit(1);
    }

    // 3. Connect to /service/control and /service/events
    int control_fd = open("/service/control", O_WRONLY);
    int events_fd = open("/service/events", O_RDONLY);

    // 4. Pump initial bootstrap services from /etc/services.conf
    bootstrap_services(control_fd, events_fd);

    close(control_fd);
    close(events_fd);

    // // 7. Zombie reaper & watchdog loop
    // int status;
    // while (1) {
    //     waitpid(-1, &status, WUNTRACED);
    // }

    return 0;
}