// echoes every connection on port 8080, all in one process
#include <netinet/in.h>
#include <stdio.h>
#include <sys/epoll.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <unistd.h>
int main(void) {
    struct rlimit r = {60000, 60000};
    setrlimit(RLIMIT_NOFILE, &r);
    int l = socket(AF_INET, SOCK_STREAM, 0), one = 1, e = epoll_create1(0);
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(8080)};
    setsockopt(l, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    if (bind(l, (void *)&a, sizeof a) || listen(l, 4096)) { perror("listen"); return 1; }
    struct epoll_event v = {.events = EPOLLIN, .data.fd = l}, got[256];
    epoll_ctl(e, EPOLL_CTL_ADD, l, &v);
    for (;;) {
        int n = epoll_wait(e, got, 256, -1);
        for (int i = 0; i < n; i++) {
            int fd = got[i].data.fd;
            if (fd == l) {
                v.data.fd = accept(l, 0, 0);
                if (v.data.fd >= 0) epoll_ctl(e, EPOLL_CTL_ADD, v.data.fd, &v);
                continue;
            }
            char b[4096];
            ssize_t k = read(fd, b, sizeof b);
            if (k <= 0) { close(fd); continue; }
            for (ssize_t d = 0, w; d < k; d += w)
                if ((w = write(fd, b + d, k - d)) <= 0) break;
        }
    }
}
