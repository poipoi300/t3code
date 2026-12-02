#define _GNU_SOURCE
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <unistd.h>

/* Test shim for the launcher crash matrix; preloaded only into the launcher process itself.
 *   KILL_AT=n        SIGKILL just before the nth mutating call on a path under "probe-home"
 *   KILL_LOG=file    append every counted call: "<n> <op> <a> <b>"
 *   EBUSY_DST=text   fail rename(staged `.restore-` file, dst) with EBUSY when dst contains text and exists
 *   EBUSY_LOG=file   append every injected EBUSY
 *   READDIR_ORDER=asc|desc   serve every directory listing sorted by name, so the order is the same on every filesystem
 *   FSYNC_FAIL=suffix        fsync(2) of a path ending in suffix fails with EIO
 */
static long counter = 0, kill_at = -1;
static pid_t main_pid = 0;
static FILE *logf = NULL, *ebusy_logf = NULL;
static const char *marker = "probe-home";
static const char *ebusy_dst = NULL;
static int order = 0; /* 0 native, 1 asc, -1 desc */
static const char *fsync_fail = NULL;

__attribute__((constructor)) static void init(void) {
  const char *k = getenv("KILL_AT");
  kill_at = k ? atol(k) : -1;
  main_pid = getpid();
  const char *l = getenv("KILL_LOG");
  if (l) logf = fopen(l, "a");
  ebusy_dst = getenv("EBUSY_DST");
  const char *el = getenv("EBUSY_LOG");
  if (el) ebusy_logf = fopen(el, "a");
  fsync_fail = getenv("FSYNC_FAIL");
  const char *o = getenv("READDIR_ORDER");
  if (o && !strcmp(o, "asc")) order = 1;
  if (o && !strcmp(o, "desc")) order = -1;
  unsetenv("LD_PRELOAD");
}

static void hit(const char *op, const char *a, const char *b) {
  if (getpid() != main_pid) return;
  if (a && a[0] == '/' && !strstr(a, marker)) return;
  counter++;
  if (logf) {
    fprintf(logf, "%ld %s %s %s\n", counter, op, a ? a : "-", b ? b : "");
    fflush(logf);
  }
  if (kill_at >= 0 && counter == kill_at) {
    raise(SIGKILL);
  }
}

#define REAL(name, ret, args) \
  static ret (*real_##name) args; \
  if (!real_##name) real_##name = dlsym(RTLD_NEXT, #name)

static int ebusy_match(const char *a, const char *b) {
  return getpid() == main_pid && ebusy_dst && a && b && strstr(a, ".restore-") && strstr(b, ebusy_dst) && access(b, F_OK) == 0;
}
static int inject_ebusy(const char *a, const char *b) {
  if (!ebusy_match(a, b)) return 0;
  if (ebusy_logf) { fprintf(ebusy_logf, "%s\n", b); fflush(ebusy_logf); }
  errno = EBUSY;
  return 1;
}

int rename(const char *a, const char *b) { hit("rename", a, b); if (inject_ebusy(a, b)) return -1; REAL(rename,int,(const char*,const char*)); return real_rename(a,b); }
int renameat(int fa, const char *a, int fb, const char *b) { hit("renameat", a, b); REAL(renameat,int,(int,const char*,int,const char*)); return real_renameat(fa,a,fb,b); }
int renameat2(int fa, const char *a, int fb, const char *b, unsigned f) { hit("renameat2", a, b); REAL(renameat2,int,(int,const char*,int,const char*,unsigned)); return real_renameat2(fa,a,fb,b,f); }
int unlink(const char *a) { hit("unlink", a, ""); REAL(unlink,int,(const char*)); return real_unlink(a); }
int unlinkat(int d, const char *a, int f) { hit("unlinkat", a, d==AT_FDCWD?"cwd":"dirfd"); REAL(unlinkat,int,(int,const char*,int)); return real_unlinkat(d,a,f); }
int rmdir(const char *a) { hit("rmdir", a, ""); REAL(rmdir,int,(const char*)); return real_rmdir(a); }
int mkdir(const char *a, mode_t m) { hit("mkdir", a, ""); REAL(mkdir,int,(const char*,mode_t)); return real_mkdir(a,m); }
/* Counts the call and returns 1 when it must fail (FSYNC_FAIL matches the fd's path). */
static int hit_fd(const char *op, int fd) {
  char link[64], path[4096];
  snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
  ssize_t n = readlink(link, path, sizeof path - 1);
  if (n <= 0) return 0;
  path[n] = 0;
  if (path[0] != '/') return 0; /* pipes, sockets, anonymous inodes: not our files */
  hit(op, path, "");
  if (fsync_fail && getpid() == main_pid && strstr(path, marker)) {
    size_t pl = strlen(path), sl = strlen(fsync_fail);
    return pl >= sl && !strcmp(path + pl - sl, fsync_fail);
  }
  return 0;
}
int fsync(int fd) { if (hit_fd("fsync", fd)) { errno = EIO; return -1; } REAL(fsync,int,(int)); return real_fsync(fd); }
int fdatasync(int fd) { hit_fd("fdatasync", fd); REAL(fdatasync,int,(int)); return real_fdatasync(fd); }
int chmod(const char *a, mode_t m) { hit("chmod", a, ""); REAL(chmod,int,(const char*,mode_t)); return real_chmod(a,m); }
int fchmod(int fd, mode_t m) { hit_fd("fchmod", fd); REAL(fchmod,int,(int,mode_t)); return real_fchmod(fd,m); }
int fchmodat(int d, const char *a, mode_t m, int f) { hit("fchmodat", a, d==AT_FDCWD?"cwd":"dirfd"); REAL(fchmodat,int,(int,const char*,mode_t,int)); return real_fchmodat(d,a,m,f); }
int ftruncate(int fd, off_t n) { hit_fd("ftruncate", fd); REAL(ftruncate,int,(int,off_t)); return real_ftruncate(fd,n); }
int ftruncate64(int fd, off_t n) { hit_fd("ftruncate", fd); REAL(ftruncate64,int,(int,off_t)); return real_ftruncate64(fd,n); }
int symlink(const char *a, const char *b) { hit("symlink", b, a); REAL(symlink,int,(const char*,const char*)); return real_symlink(a,b); }
int link(const char *a, const char *b) { hit("link", a, b); REAL(link,int,(const char*,const char*)); return real_link(a,b); }
static int is_mut(int flags) { return flags & (O_CREAT | O_TRUNC | O_WRONLY | O_RDWR); }
int open64(const char *a, int flags, ...) { mode_t m = 0; if (flags & O_CREAT) { va_list ap; va_start(ap, flags); m = va_arg(ap, mode_t); va_end(ap);} if (is_mut(flags)) hit("open", a, ""); REAL(open64,int,(const char*,int,...)); return real_open64(a, flags, m); }
int open(const char *a, int flags, ...) { mode_t m = 0; if (flags & O_CREAT) { va_list ap; va_start(ap, flags); m = va_arg(ap, mode_t); va_end(ap);} if (is_mut(flags)) hit("open", a, ""); REAL(open,int,(const char*,int,...)); return real_open(a, flags, m); }
int openat64(int d, const char *a, int flags, ...) { mode_t m = 0; if (flags & O_CREAT) { va_list ap; va_start(ap, flags); m = va_arg(ap, mode_t); va_end(ap);} if (is_mut(flags)) hit("openat", a, d==AT_FDCWD?"cwd":"dirfd"); REAL(openat64,int,(int,const char*,int,...)); return real_openat64(d, a, flags, m); }
int openat(int d, const char *a, int flags, ...) { mode_t m = 0; if (flags & O_CREAT) { va_list ap; va_start(ap, flags); m = va_arg(ap, mode_t); va_end(ap);} if (is_mut(flags)) hit("openat", a, d==AT_FDCWD?"cwd":"dirfd"); REAL(openat,int,(int,const char*,int,...)); return real_openat(d, a, flags, m); }
ssize_t copy_file_range(int a, long *b, int c, long *d, size_t n, unsigned f) { hit("copy_file_range", "-", ""); REAL(copy_file_range,ssize_t,(int,long*,int,long*,size_t,unsigned)); return real_copy_file_range(a,b,c,d,n,f); }

/* Directory listings: the whole directory is read on the first call and replayed sorted. */
struct listing { DIR *dir; struct dirent64 **ents; int n, i; struct listing *next; };
static struct listing *listings = NULL;
static pthread_mutex_t listings_lock = PTHREAD_MUTEX_INITIALIZER;
static int by_name_asc(const void *x, const void *y) { return strcmp((*(struct dirent64 *const *)x)->d_name, (*(struct dirent64 *const *)y)->d_name); }
static int by_name_desc(const void *x, const void *y) { return -by_name_asc(x, y); }
static struct dirent64 *sorted_readdir(DIR *d) {
  REAL(readdir64, struct dirent64 *, (DIR *));
  pthread_mutex_lock(&listings_lock);
  struct listing *l = listings;
  while (l && l->dir != d) l = l->next;
  if (!l) {
    l = calloc(1, sizeof *l);
    l->dir = d;
    int cap = 0;
    struct dirent64 *e;
    while ((e = real_readdir64(d))) {
      if (l->n == cap) { cap = cap ? cap * 2 : 16; l->ents = realloc(l->ents, cap * sizeof *l->ents); }
      l->ents[l->n] = malloc(e->d_reclen);
      memcpy(l->ents[l->n], e, e->d_reclen);
      l->n++;
    }
    qsort(l->ents, l->n, sizeof *l->ents, order > 0 ? by_name_asc : by_name_desc);
    l->next = listings;
    listings = l;
  }
  struct dirent64 *r = l->i < l->n ? l->ents[l->i++] : NULL;
  pthread_mutex_unlock(&listings_lock);
  return r;
}
struct dirent64 *readdir64(DIR *d) {
  REAL(readdir64, struct dirent64 *, (DIR *));
  if (!order || getpid() != main_pid) return real_readdir64(d);
  return sorted_readdir(d);
}
struct dirent *readdir(DIR *d) { return (struct dirent *)readdir64(d); }
int closedir(DIR *d) {
  REAL(closedir, int, (DIR *));
  pthread_mutex_lock(&listings_lock);
  for (struct listing **p = &listings; *p; p = &(*p)->next) {
    if ((*p)->dir == d) {
      struct listing *l = *p;
      *p = l->next;
      for (int i = 0; i < l->n; i++) free(l->ents[i]);
      free(l->ents);
      free(l);
      break;
    }
  }
  pthread_mutex_unlock(&listings_lock);
  return real_closedir(d);
}
