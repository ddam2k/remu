/* A tiny Linux x86-64 TCP/UDP echo service for the Alpine network tests. */
#ifndef TEST_TCP_PORT
#define TEST_TCP_PORT 29173
#endif
typedef unsigned long usize;
struct address { unsigned short family, port; unsigned int ip; unsigned char pad[8]; };

static long call(long number, long a, long b, long c, long d, long e, long f)
{
    register long r10 asm("r10") = d;
    register long r8 asm("r8") = e;
    register long r9 asm("r9") = f;
    long result;
    asm volatile("syscall" : "=a"(result) : "a"(number), "D"(a), "S"(b), "d"(c),
                 "r"(r10), "r"(r8), "r"(r9) : "rcx", "r11", "memory");
    return result;
}

static long bind_port(int type, unsigned short port)
{
    struct address local = { .family = 2, .port = __builtin_bswap16(port) };
    long fd = call(41, 2, type, 0, 0, 0, 0);
    if (fd < 0 || call(49, fd, (long)&local, sizeof local, 0, 0, 0) < 0)
        call(60, 1, 0, 0, 0, 0, 0);
    return fd;
}

void _start(void)
{
    long tcp = bind_port(1, TEST_TCP_PORT);
    long udp = bind_port(2, TEST_TCP_PORT + 1);
    if (call(50, tcp, 4, 0, 0, 0, 0) < 0)
        call(60, 2, 0, 0, 0, 0, 0);
    struct { int fd; short events, revents; } fds[2] = { { tcp, 1, 0 }, { udp, 1, 0 } };
    for (;;) {
        char buffer[512];
        if (call(7, (long)fds, 2, -1, 0, 0, 0) < 0)
            continue;
        if (fds[0].revents & 1) {
            long peer = call(43, tcp, 0, 0, 0, 0, 0);
            if (peer >= 0) {
                long len = call(0, peer, (long)buffer, sizeof buffer, 0, 0, 0);
                if (len > 0)
                    call(1, peer, (long)buffer, len, 0, 0, 0);
                call(3, peer, 0, 0, 0, 0, 0);
            }
        }
        if (fds[1].revents & 1) {
            struct address source;
            unsigned int size = sizeof source;
            long len = call(45, udp, (long)buffer, sizeof buffer, 0, (long)&source, (long)&size);
            if (len > 0)
                call(44, udp, (long)buffer, len, 0, (long)&source, size);
        }
    }
}
