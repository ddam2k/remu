/* CUDA 10.2 lacks cuFuncGetParamInfo. Decode the guest's own compiled kernel
 * metadata with the matching SDK's cuobjdump to produce a packed launch. */
#define _GNU_SOURCE
#include "legacy_params.h"
#if CUDA_VERSION < 11000
#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define MAX_PARAMS 256
struct parameter { unsigned offset, size; };
struct remu_legacy_layout {
    unsigned count, size;
    struct parameter parameters[MAX_PARAMS];
};

static int parse_layout(FILE *output, const char *name, struct remu_legacy_layout *layout)
{
    char *line=NULL;
    size_t capacity=0;
    int found=0, active=0, valid=1;
    unsigned total=0;
    while (getline(&line,&capacity,output)>=0) {
        if (line[0]=='.') {
            if (active) active=0;
            if (!strncmp(line,".nv.info.",9)) {
                line[strcspn(line,"\r\n")]='\0';
                if (!strcmp(line+9,name) && !found) { active=1; found=1; }
            }
        }
        if (!active) continue;
        if (strstr(line,"EIATTR_KPARAM_INFO")) {
            unsigned index, ordinal, offset, size;
            if (getline(&line,&capacity,output)<0 || getline(&line,&capacity,output)<0 ||
                sscanf(line," Value: Index : %x Ordinal : %x Offset : %x Size : %x",
                       &index,&ordinal,&offset,&size)!=4) {
                valid=0;
                continue;
            }
            if (ordinal>=MAX_PARAMS || !size || offset>=REMU_LEGACY_MAX_BYTES ||
                size>REMU_LEGACY_MAX_BYTES-offset || layout->parameters[ordinal].size) {
                valid=0;
                continue;
            }
            layout->parameters[ordinal]=(struct parameter){offset,size};
            if (layout->count<=ordinal) layout->count=ordinal+1;
            if (layout->size<offset+size) layout->size=offset+size;
        } else if (strstr(line,"EIATTR_CBANK_PARAM_SIZE")) {
            /* The next two lines contain the format and bank size. */
            if (getline(&line,&capacity,output)<0 || getline(&line,&capacity,output)<0 ||
                sscanf(line," Value: %x",&total)!=1) valid=0;
        }
    }
    free(line);
    if (!found || !valid || total>REMU_LEGACY_MAX_BYTES ||
        (total && (!layout->count || total<layout->size))) return 0;
    if (total) layout->size=total;
    for (unsigned i=0;i<layout->count;++i) {
        struct parameter p=layout->parameters[i];
        if (!p.size) return 0;
        for (unsigned j=0;j<i;++j) {
            struct parameter q=layout->parameters[j];
            if (p.offset<q.offset+q.size && q.offset<p.offset+p.size) return 0;
        }
    }
    return !ferror(output);
}

struct remu_legacy_layout *remu_legacy_read_layout(const void *image, size_t size,
    const char *name, int major, int minor)
{
    const char *tool=getenv("REMU_CUOBJDUMP");
    if (!tool || !*tool) tool="/usr/local/cuda/bin/cuobjdump";
    char path[]="/tmp/remu-cuda-fatbin-XXXXXX";
    int fd=mkostemp(path,O_CLOEXEC);
    if (fd<0) return NULL;
    FILE *file=fdopen(fd,"wb");
    if (!file) { close(fd); unlink(path); return NULL; }
    int written=fwrite(image,1,size,file)==size;
    if (fclose(file) || !written) { unlink(path); return NULL; }
    int pipefd[2];
    if (pipe2(pipefd,O_CLOEXEC)) { unlink(path); return NULL; }
    char arch[32];
    snprintf(arch,sizeof(arch),"sm_%d%d",major,minor);
    char *argv[]={(char *)tool,"--dump-elf","--gpu-architecture",arch,"--function",(char *)name,path,NULL};
    posix_spawn_file_actions_t actions;
    int rc=posix_spawn_file_actions_init(&actions);
    pid_t child;
    if (!rc) {
        rc=posix_spawn_file_actions_addclose(&actions,pipefd[0]);
        if (!rc) rc=posix_spawn_file_actions_adddup2(&actions,pipefd[1],STDOUT_FILENO);
        if (!rc) rc=posix_spawn_file_actions_addclose(&actions,pipefd[1]);
        char *envp[]={"LC_ALL=C",NULL};
        if (!rc) rc=posix_spawn(&child,tool,&actions,NULL,argv,envp);
        posix_spawn_file_actions_destroy(&actions);
    }
    close(pipefd[1]);
    struct remu_legacy_layout *layout=NULL;
    if (!rc) {
        FILE *output=fdopen(pipefd[0],"r");
        if (output) {
            layout=calloc(1,sizeof(*layout));
            if (!layout || !parse_layout(output,name,layout)) { free(layout); layout=NULL; }
            fclose(output);
        } else close(pipefd[0]);
        int status;
        pid_t waited;
        do { waited=waitpid(child,&status,0); } while (waited<0 && errno==EINTR);
        if (waited!=child || !WIFEXITED(status) || WEXITSTATUS(status)) { free(layout); layout=NULL; }
    } else close(pipefd[0]);
    unlink(path);
    if (!layout) fprintf(stderr,"REMu CUDA 10.2 could not read parameter layout for %s (%s)\n",name,arch);
    return layout;
}

CUresult remu_legacy_pack(const struct remu_legacy_layout *layout, void **args,
    unsigned char *buffer, size_t *size)
{
    if (!layout || (layout->count && !args)) return CUDA_ERROR_INVALID_VALUE;
    memset(buffer,0,layout->size);
    for (unsigned i=0;i<layout->count;++i) {
        if (!args[i]) return CUDA_ERROR_INVALID_VALUE;
        struct parameter parameter=layout->parameters[i];
        memcpy(buffer+parameter.offset,args[i],parameter.size);
    }
    *size=layout->size;
    return CUDA_SUCCESS;
}
#endif
