#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static double now_ms(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec*1000.0+t.tv_nsec/1000000.0; }
static void fail(const char *s) { perror(s); exit(1); }
int main(int argc, char **argv) {
 if (argc != 2) { fprintf(stderr, "usage: rbdbench seqwrite|seqread|randread|syncwrite\n"); return 2; }
 const size_t mib=1048576, kib4=4096;
 void *buf; if (posix_memalign(&buf,4096,mib)) fail("memalign");
 for(size_t j=0;j<mib;j++) ((unsigned char*)buf)[j]=(unsigned char)(j*47+13);
 int fd=open("/dev/vdb",O_RDWR|O_DIRECT); if(fd<0) fail("open /dev/vdb");
 double start=now_ms(); size_t bytes=0; int ops=0;
 if (!strcmp(argv[1],"seqwrite")) {
  for(int i=0;i<8;i++) { if(pwrite(fd,buf,mib,(off_t)i*mib)!=(ssize_t)mib) fail("pwrite"); bytes+=mib; ops++; }
  if(fsync(fd)) fail("fsync");
 } else if (!strcmp(argv[1],"seqread")) {
  for(int i=0;i<8;i++) { if(pread(fd,buf,mib,(off_t)i*mib)!=(ssize_t)mib) fail("pread"); bytes+=mib; ops++; }
 } else if (!strcmp(argv[1],"randread")) {
  uint32_t x=0x12345678;
  for(int i=0;i<128;i++) { x=x*1664525+1013904223; off_t off=(off_t)(x%2048)*kib4; if(pread(fd,buf,kib4,off)!=(ssize_t)kib4) fail("pread4k"); bytes+=kib4; ops++; }
 } else if (!strcmp(argv[1],"syncwrite")) {
  for(int i=0;i<32;i++) { off_t off=(off_t)(i*251%2048)*kib4; if(pwrite(fd,buf,kib4,off)!=(ssize_t)kib4) fail("pwrite4k"); if(fsync(fd)) fail("fsync4k"); bytes+=kib4; ops++; }
 } else { fprintf(stderr,"unknown test\n"); return 2; }
 double elapsed=now_ms()-start;
 printf("BENCH %s %.3f %d %zu\n",argv[1],elapsed,ops,bytes); fflush(stdout);
 close(fd); free(buf); return 0;
}
