// Which functions of a program run, each once: LD_PRELOAD=fnrec.so FNREC=TABLE FNREC_HITS=FILE program ...   (arm64 Linux)
//
// TABLE holds sorted 64-bit addresses of function entries in the program's file (order.py --table). A breakpoint goes on each entry; the
// first process to reach one puts the instruction back for itself and marks the entry's byte in FILE, which every process maps shared.
// Children that are forked inherit the breakpoints, children that are executed load this library again. Only programs whose file is the
// one TABLE was made from may be recorded, and only with their sandbox off: this is for making an ordering file, not for measuring.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <link.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>

#define BRK 0xd42acf00u // brk #0x5678
#define IS_BRK(w) (((w) & 0xffe0001fu) == 0xd4200000u)
static uint64_t *at; static size_t n; static uint32_t *was; static uint8_t *hit; static uintptr_t base; static int on;
static __typeof__(sigaction) *real_sigaction; static __typeof__(sigprocmask) *real_mask, *real_tmask;

static void trap(int sig, siginfo_t *si, void *u) {
  ucontext_t *c = u; uint64_t pc = c->uc_mcontext.pc - base; size_t lo = 0, hi = n; int e = errno;
  while (lo < hi) { size_t m = (lo + hi) / 2; if (at[m] < pc) lo = m + 1; else hi = m; }
  int entry = lo < n && at[lo] == pc; if (entry) hit[lo] = 1; // two threads may be here: both write the same
  // A real trap, a function's own brk at its entry included: take it. Putting that one back would trap for ever.
  if (!entry || IS_BRK(was[lo])) { struct sigaction d = {.sa_handler = SIG_DFL}; real_sigaction(SIGTRAP, &d, 0); return; }
  uint32_t *p = (uint32_t *)(base + pc);
  __atomic_store_n(p, was[lo], __ATOMIC_SEQ_CST); __builtin___clear_cache((char *)p, (char *)(p + 1)); errno = e;
}

// Chromium clears handlers and masks around the start of a process: this one signal stays.
int sigaction(int s, const struct sigaction *a, struct sigaction *o) {
  if (!real_sigaction) real_sigaction = dlsym(RTLD_NEXT, "sigaction");
  if (on && s == SIGTRAP) { if (o) memset(o, 0, sizeof *o); return 0; }
  return real_sigaction(s, a, o);
}
sighandler_t signal(int s, sighandler_t h) { struct sigaction a = {.sa_handler = h, .sa_flags = SA_RESTART}, o; return sigaction(s, &a, &o) ? SIG_ERR : o.sa_handler; }
static int mask(__typeof__(sigprocmask) *f, int how, const sigset_t *s, sigset_t *o) {
  sigset_t t; if (s && on && how != SIG_UNBLOCK) { t = *s; sigdelset(&t, SIGTRAP); s = &t; } return f(how, s, o); }
int sigprocmask(int how, const sigset_t *s, sigset_t *o) { if (!real_mask) real_mask = dlsym(RTLD_NEXT, "sigprocmask"); return mask(real_mask, how, s, o); }
int pthread_sigmask(int how, const sigset_t *s, sigset_t *o) { if (!real_tmask) real_tmask = dlsym(RTLD_NEXT, "pthread_sigmask"); return mask(real_tmask, how, s, o); }
long syscall(long nr, ...) {
  va_list v; long a[6]; va_start(v, nr); for (int i = 0; i < 6; i++) a[i] = va_arg(v, long); va_end(v); uint64_t set;
  if (on && nr == SYS_rt_sigaction && a[0] == SIGTRAP) { if (a[2]) memset((void *)a[2], 0, 32); return 0; }
  if (on && nr == SYS_rt_sigprocmask && a[1] && a[0] != SIG_UNBLOCK) { set = *(uint64_t *)a[1] & ~(1ull << (SIGTRAP - 1)); a[1] = (long)&set; }
  register long x8 __asm__("x8") = nr, x0 __asm__("x0") = a[0], x1 __asm__("x1") = a[1], x2 __asm__("x2") = a[2], x3 __asm__("x3") = a[3], x4 __asm__("x4") = a[4], x5 __asm__("x5") = a[5];
  __asm__ volatile("svc 0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5) : "memory", "cc");
  if (x0 < 0 && x0 > -4096) { errno = -x0; return -1; } return x0;
}

static int text(struct dl_phdr_info *i, size_t z, void *d) { // the first entry is the program itself
  base = i->dlpi_addr;
  for (int k = 0; k < i->dlpi_phnum; k++) { const ElfW(Phdr) *p = &i->dlpi_phdr[k]; if (p->p_type != PT_LOAD || !(p->p_flags & PF_X)) continue;
    uintptr_t a = (base + p->p_vaddr) & ~4095ul, e = (base + p->p_vaddr + p->p_memsz + 4095) & ~4095ul;
    if (at[0] < p->p_vaddr || at[n - 1] >= p->p_vaddr + p->p_filesz) return 2;
    return mprotect((void *)a, e - a, PROT_READ | PROT_WRITE | PROT_EXEC) ? 3 : 1; }
  return 2;
}
static void die(const char *m) { write(2, "fnrec: ", 7); write(2, m, strlen(m)); write(2, "\n", 1); _exit(97); }
__attribute__((constructor)) static void begin(void) {
  char exe[4096]; const char *t = getenv("FNREC"), *h = getenv("FNREC_HITS"), *name = getenv("FNREC_NAME"); struct stat s; if (!t || !h || !name) return;
  ssize_t l = readlink("/proc/self/exe", exe, sizeof exe - 1); if (l < 0) return; exe[l] = 0; char *b = strrchr(exe, '/'); if (!b || strcmp(b + 1, name)) return;
  int f = open(t, O_RDONLY | O_CLOEXEC); if (f < 0 || fstat(f, &s) || !s.st_size) die("no table"); n = s.st_size / 8; at = mmap(0, s.st_size, PROT_READ, MAP_PRIVATE, f, 0); close(f);
  f = open(h, O_RDWR | O_CREAT | O_CLOEXEC, 0666); if (f < 0 || ftruncate(f, n)) die("no hits file"); hit = mmap(0, n, PROT_READ | PROT_WRITE, MAP_SHARED, f, 0); close(f);
  was = mmap(0, n * 4, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0); if (at == MAP_FAILED || hit == MAP_FAILED || was == MAP_FAILED) die("no memory");
  struct sigaction a = {.sa_sigaction = trap, .sa_flags = SA_SIGINFO | SA_NODEFER | SA_RESTART | SA_ONSTACK}; if (sigaction(SIGTRAP, &a, 0)) die("no handler");
  int r = dl_iterate_phdr(text, 0); if (r != 1) die(r == 3 ? "the program's code cannot be made writable" : "the table is not this program's");
  real_tmask = dlsym(RTLD_NEXT, "pthread_sigmask"); sigset_t u; sigemptyset(&u); sigaddset(&u, SIGTRAP); sigprocmask(SIG_UNBLOCK, &u, 0); on = 1;
  for (size_t i = 0; i < n; i++) { uint32_t *p = (uint32_t *)(base + at[i]); was[i] = *p; if (!IS_BRK(*p)) *p = BRK; }
  __builtin___clear_cache((char *)(base + at[0]), (char *)(base + at[n - 1] + 4));
}
