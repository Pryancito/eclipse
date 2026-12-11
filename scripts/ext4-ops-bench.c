/*
 * The workload of linux-object/src/fs/eclipsefs_ext4_bench.rs through
 * Linux's syscalls, to compare EclipseFS with ext4 operation by operation.
 *
 *   gcc -O2 -o /tmp/ext4bench scripts/ext4-ops-bench.c
 *   truncate -s 1G /dev/shm/e4.img && mkfs.ext4 -q -F /dev/shm/e4.img
 *   mkdir -p /mnt/e4 && mount -o loop /dev/shm/e4.img /mnt/e4
 *   mkdir /mnt/e4/run1 && /tmp/ext4bench /mnt/e4/run1
 *
 * Use a fresh directory for every run.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <dirent.h>
#include <time.h>
#include <sys/stat.h>
static double now(){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec+t.tv_nsec/1e9;}
#define IGN(x) do{if((x)<0)perror(#x);}while(0)
#define REP(name,n,t) printf("%-28s %10.2f us/op\n",name,(t)*1e6/(n))
int main(int c,char**v){
  if(c<2||chdir(v[1])){fprintf(stderr,"usage: %s DIR\n",v[0]);return 1;} char p[256]; int N=10000; double t; static char buf[1<<20]; memset(buf,7,sizeof buf);
  mkdir("d",0755);
  t=now(); for(int i=0;i<N;i++){sprintf(p,"d/f%06d",i);int fd=open(p,O_CREAT|O_WRONLY,0644);close(fd);} REP("create",N,now()-t);
  struct stat st; t=now(); for(int i=0;i<N;i++){sprintf(p,"d/f%06d",i);stat(p,&st);} REP("stat",N,now()-t);
  t=now(); for(int r=0;r<10;r++){DIR*d=opendir("d");struct dirent*e;int k=0;while((e=readdir(d)))k++;closedir(d);} REP("readdir (per entry)",10*N,now()-t);
  t=now(); for(int i=0;i<N;i++){char q[256];sprintf(p,"d/f%06d",i);sprintf(q,"d/g%06d",i);rename(p,q);} REP("rename",N,now()-t);
  t=now(); for(int i=0;i<N;i++){sprintf(p,"d/g%06d",i);unlink(p);} REP("unlink",N,now()-t);
  t=now(); for(int i=0;i<2000;i++){sprintf(p,"d/s%06d",i);int fd=open(p,O_CREAT|O_WRONLY,0644);IGN(write(fd,buf,4000));close(fd);} REP("create+write 4000B",2000,now()-t);
  t=now(); for(int i=0;i<2000;i++){sprintf(p,"d/m%06d",i);mkdir(p,0755);} REP("mkdir",2000,now()-t);
  mkdir("a",0755);mkdir("a/b",0755);mkdir("a/b/c",0755);mkdir("a/b/c/d",0755);close(open("a/b/c/d/x",O_CREAT|O_WRONLY,0644));
  t=now(); for(int i=0;i<100000;i++)stat("a/b/c/d/x",&st); REP("stat 5-deep path",100000,now()-t);
  int fd=open("big",O_CREAT|O_RDWR,0644);
  t=now(); for(int i=0;i<256;i++)IGN(write(fd,buf,1<<20)); double s=now()-t; printf("%-28s %10.1f MiB/s\n","seq write 1MiB",256/s);
  t=now(); for(int i=0;i<256;i++)IGN(pread(fd,buf,1<<20,(off_t)i<<20)); s=now()-t; printf("%-28s %10.1f MiB/s\n","seq read warm 1MiB",256/s);
  srand(1); t=now(); for(int i=0;i<20000;i++)IGN(pwrite(fd,buf,4096,(off_t)(rand()%16384)*4096)); REP("rand write 4K",20000,now()-t);
  t=now(); for(int i=0;i<100000;i++)IGN(pread(fd,buf,4096,(off_t)(rand()%16384)*4096)); REP("rand read 4K warm",100000,now()-t);
  t=now(); fsync(fd); REP("fsync (ms)",1000,now()-t);
  t=now(); sync(); REP("sync (ms)",1000,now()-t);
  return 0;}
