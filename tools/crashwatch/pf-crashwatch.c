/* pf-crashwatch: waits for the Punktfunk app on an LG TV and writes down where it crashes.
 *
 * Run as root on the TV:  ./pf-crashwatch [-n process-name] [-o report-file]
 *
 * It traces the running app, so it works with the released build and does not depend on LG's
 * own crash handler. The report names code addresses, libraries and functions. It holds no
 * memory contents: a stack word is printed only when it is a return address, and a register
 * only when it points into code or is a plain small number.
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ptrace.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef __arm__
#error "32-bit ARM only"
#endif
#define EV_STOP 128
#define MAX_MAPS 2048
#define MAX_TIDS 512
#define MAX_WARNINGS 8 /* a crash is always reported, however many warnings came first */
#define MAX_CRASHES 8

struct map { uint32_t lo, hi, off, base; int x; char path[200]; };
static struct map maps[MAX_MAPS];
static int nmaps, memfd = -1, pid;
static FILE *rep;
struct th { pid_t tid; int stopped, status; };
static struct th tids[MAX_TIDS];
static int ntids;

static void out(const char *f, ...)
{
	va_list a;
	va_start(a, f); vfprintf(rep, f, a); va_end(a);
	va_start(a, f); vprintf(f, a); va_end(a);
	fflush(rep); fflush(stdout);
}

static int rd(uint32_t at, void *to, size_t n) { return pread64(memfd, to, n, at) == (ssize_t)n; }

static void load_maps(void)
{
	char p[64], l[512];
	snprintf(p, sizeof p, "/proc/%d/maps", pid);
	FILE *f = fopen(p, "r");
	nmaps = 0;
	while (f && fgets(l, sizeof l, f) && nmaps < MAX_MAPS) {
		struct map *m = &maps[nmaps];
		char perm[8] = "";
		m->path[0] = 0;
		if (sscanf(l, "%x-%x %7s %x %*s %*s %199[^\n]", &m->lo, &m->hi, perm, &m->off, m->path) < 4)
			continue;
		m->x = perm[2] == 'x';
		m->base = 0;
		for (int i = nmaps; i >= 0; i--)
			if (maps[i].off == 0 && m->path[0] == '/' && !strcmp(maps[i].path, m->path)) { m->base = maps[i].lo; break; }
		nmaps++;
	}
	if (f) fclose(f);
}

static struct map *code_at(uint32_t a)
{
	for (int i = 0; i < nmaps; i++)
		if (maps[i].x && a >= maps[i].lo && a < maps[i].hi) return &maps[i];
	return 0;
}

/* The file's own address of `a`: what a disassembler of that file shows. */
static uint32_t load_bias(uint32_t base)
{
	Elf32_Ehdr e; Elf32_Phdr ph;
	if (!base || !rd(base, &e, sizeof e) || memcmp(e.e_ident, ELFMAG, 4)) return base;
	for (int i = 0; i < e.e_phnum && i < 32; i++)
		if (rd(base + e.e_phoff + i * sizeof ph, &ph, sizeof ph) && ph.p_type == PT_LOAD)
			return base - (ph.p_vaddr & ~0xfffu);
	return base;
}

/* Nearest exported function at or below `a`, read from the library's image in memory. */
static int symbol(uint32_t base, uint32_t a, char *name, size_t n, uint32_t *dist)
{
	Elf32_Ehdr e; Elf32_Phdr ph; Elf32_Dyn d;
	uint32_t bias = load_bias(base), sym = 0, str = 0, best = 0, bname = 0;
	if (!base || !rd(base, &e, sizeof e) || memcmp(e.e_ident, ELFMAG, 4)) return 0;
	for (int i = 0; i < e.e_phnum && i < 32; i++) {
		if (!rd(base + e.e_phoff + i * sizeof ph, &ph, sizeof ph) || ph.p_type != PT_DYNAMIC) continue;
		for (uint32_t q = bias + ph.p_vaddr; rd(q, &d, sizeof d) && d.d_tag != DT_NULL; q += sizeof d) {
			if (d.d_tag == DT_SYMTAB) sym = d.d_un.d_ptr;
			if (d.d_tag == DT_STRTAB) str = d.d_un.d_ptr;
		}
	}
	if (sym && sym < base) sym += bias;
	if (str && str < base) str += bias;
	if (!sym || str <= sym) return 0;
	for (uint32_t s = sym; s < str; ) {
		Elf32_Sym b[256];
		uint32_t c = (str - s) / sizeof *b;
		if (!c) break;
		if (c > 256) c = 256;
		if (!rd(s, b, c * sizeof *b)) break;
		for (uint32_t i = 0; i < c; i++) {
			uint32_t v = (b[i].st_value & ~1u) + bias;
			if (ELF32_ST_TYPE(b[i].st_info) == STT_FUNC && b[i].st_shndx && v <= a && v > best) { best = v; bname = b[i].st_name; }
		}
		s += c * sizeof *b;
	}
	if (!best || pread64(memfd, name, n - 1, str + bname) <= 0) return 0;
	name[n - 1] = 0;
	*dist = a - best;
	return 1;
}

static void where(uint32_t a)
{
	struct map *m = code_at(a & ~1u);
	char s[256]; uint32_t d;
	if (!m) { out("not in code"); return; }
	const char *b = strrchr(m->path, '/');
	out("%s+0x%x", b ? b + 1 : (m->path[0] ? m->path : "(anonymous)"), (a & ~1u) - (m->base ? load_bias(m->base) : m->lo));
	if (symbol(m->base, a & ~1u, s, sizeof s, &d)) out("  <%s+0x%x>", s, d);
}

/* Whether `a` follows a call instruction, which is what makes a stack word a return address. */
static int after_call(uint32_t a)
{
	uint16_t h[2]; uint32_t w;
	if (a & 1) {
		if (rd((a & ~1u) - 4, h, 4) && (h[0] & 0xf800) == 0xf000 && (h[1] & 0xc000) == 0xc000) return 1;
		return rd((a & ~1u) - 2, h, 2) && (h[0] & 0xff80) == 0x4780;
	}
	if ((a & 3) || !rd(a - 4, &w, 4)) return 0;
	return (w & 0x0f000000) == 0x0b000000 || (w & 0xfe000000) == 0xfa000000 || (w & 0x0ffffff0) == 0x012fff30;
}

static void stack(uint32_t sp, int most)
{
	uint32_t w[256];
	int n = 0;
	for (uint32_t p = sp & ~3u; p < (sp & ~3u) + 32768 && n < most; p += sizeof w) {
		size_t got = sizeof w;
		while (got && !rd(p, w, got)) got /= 2;
		for (size_t i = 0; i < got / 4 && n < most; i++)
			if (code_at(w[i] & ~1u) && after_call(w[i])) {
				out("    sp+0x%-5x ", p + (uint32_t)i * 4 - sp); where(w[i]); out("\n"); n++;
			}
		if (got < sizeof w) break;
	}
	if (!n) out("    no return address found on the stack\n");
}

static void comm(pid_t t, char *b, size_t n)
{
	char p[64];
	snprintf(p, sizeof p, "/proc/%d/task/%d/comm", pid, t);
	FILE *f = fopen(p, "r");
	if (!f || !fgets(b, n, f)) snprintf(b, n, "?");
	if (f) fclose(f);
	b[strcspn(b, "\n")] = 0;
}

static struct th *thread(pid_t t)
{
	for (int i = 0; i < ntids; i++) if (tids[i].tid == t) return &tids[i];
	if (ntids == MAX_TIDS) return 0;
	tids[ntids] = (struct th){ .tid = t };
	return &tids[ntids++];
}

static void forget(pid_t t)
{
	for (int i = 0; i < ntids; i++) if (tids[i].tid == t) { tids[i] = tids[--ntids]; return; }
}

static int seize_all(void)
{
	char p[64]; int added = 0;
	snprintf(p, sizeof p, "/proc/%d/task", pid);
	DIR *d = opendir(p);
	struct dirent *e;
	while (d && (e = readdir(d))) {
		pid_t t = atoi(e->d_name);
		int known = 0;
		for (int i = 0; i < ntids; i++) known |= tids[i].tid == t;
		if (t <= 0 || known) continue;
		if (!ptrace(PTRACE_SEIZE, t, 0, (void *)PTRACE_O_TRACECLONE)) { thread(t); added++; }
		else if (errno != ESRCH) { perror("trace the app (run this as root)"); exit(1); }
	}
	if (d) closedir(d);
	return added;
}

static void build_ids(void)
{
	out("\nLibraries (address range, build id, file):\n");
	for (int i = 0; i < nmaps; i++) {
		struct map *m = &maps[i];
		if (!m->x || m->path[0] != '/') continue;
		Elf32_Ehdr e; Elf32_Phdr ph; char id[64] = "-";
		uint32_t bias = load_bias(m->base);
		if (m->base && rd(m->base, &e, sizeof e) && !memcmp(e.e_ident, ELFMAG, 4))
			for (int k = 0; k < e.e_phnum && k < 32; k++) {
				if (!rd(m->base + e.e_phoff + k * sizeof ph, &ph, sizeof ph) || ph.p_type != PT_NOTE) continue;
				for (uint32_t q = bias + ph.p_vaddr, z = q + ph.p_memsz; q + 12 < z; ) {
					Elf32_Nhdr h; unsigned char x[20];
					if (!rd(q, &h, sizeof h) || h.n_namesz > 64 || h.n_descsz > 4096) break;
					uint32_t desc = q + 12 + ((h.n_namesz + 3) & ~3u);
					if (h.n_type == NT_GNU_BUILD_ID && h.n_descsz == 20 && rd(desc, x, 20))
						for (int c = 0; c < 20; c++) sprintf(id + c * 2, "%02x", x[c]);
					q = desc + ((h.n_descsz + 3) & ~3u);
				}
			}
		out("  %08x-%08x %s %s\n", m->lo, m->hi, id, m->path);
	}
}

static void report(pid_t t, int sig, int number)
{
	static const char *names[] = { "r0", "r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9", "r10", "fp", "ip", "sp", "lr", "pc", "cpsr" };
	uint32_t r[18] = { 0 }; siginfo_t si; char c[64];
	memset(&si, 0, sizeof si);
	ptrace(PTRACE_GETREGS, t, 0, r);
	ptrace(PTRACE_GETSIGINFO, t, 0, &si);
	comm(t, c, sizeof c);
	load_maps();
	out("\n==== %d: signal %d (%s), code %d, in thread %d \"%s\"\n", number, sig, strsignal(sig), si.si_code, t, c);
	if (si.si_code > 0) out("  fault address %08x\n", (uint32_t)(uintptr_t)si.si_addr);
	out("  pc %08x  ", r[15]); where(r[15] | ((r[16] >> 5) & 1)); out("\n  lr %08x  ", r[14]); where(r[14]); out("\n  registers:");
	for (int i = 0; i < 13; i++) {
		struct map *m = 0;
		for (int k = 0; k < nmaps && !m; k++) if (r[i] >= maps[k].lo && r[i] < maps[k].hi) m = &maps[k];
		if (r[i] < 4096) out(" %s=%x", names[i], r[i]);
		else out(" %s=%s", names[i], !m ? "unmapped" : m->x ? "code" : m->path[0] == '[' ? m->path : m->path[0] ? "data" : "memory");
	}
	unsigned char b[48];
	if (code_at(r[15]) && rd((r[15] & ~3u) - 24, b, sizeof b)) { out("\n  code from pc-%d:", 24 + (int)(r[15] & 3)); for (unsigned i = 0; i < sizeof b; i++) out("%s%02x", i % 4 ? "" : " ", b[i]); }
	out("\n  return addresses on its stack, nearest first:\n");
	stack(r[13], 48);

	out("  other threads:\n");
	for (int i = 0; i < ntids; i++) if (tids[i].tid != t && !tids[i].stopped) ptrace(PTRACE_INTERRUPT, tids[i].tid, 0, 0);
	for (int i = 0; i < ntids; i++) {
		struct th *o = &tids[i];
		if (o->tid == t) continue;
		for (int w = 0; w < 100 && !o->stopped; w++) {
			int st; pid_t g = waitpid(o->tid, &st, __WALL | WNOHANG);
			if (g == o->tid) { o->stopped = 1; o->status = st; } else if (g < 0) break; else usleep(2000);
		}
		if (!o->stopped || !WIFSTOPPED(o->status) || ptrace(PTRACE_GETREGS, o->tid, 0, r)) continue;
		comm(o->tid, c, sizeof c);
		out("   thread %d \"%s\" pc ", o->tid, c); where(r[15] | ((r[16] >> 5) & 1)); out("\n");
		stack(r[13], 10);
	}
}

static void go_on(pid_t t, int st)
{
	int sig = WSTOPSIG(st), ev = st >> 16;
	if (ev == EV_STOP && (sig == SIGSTOP || sig == SIGTSTP || sig == SIGTTIN || sig == SIGTTOU)) { ptrace(PTRACE_LISTEN, t, 0, 0); return; }
	/* GLib stops itself with SIGTRAP at a critical warning under G_DEBUG. The app goes on from there. */
	ptrace(PTRACE_CONT, t, 0, (void *)(intptr_t)(ev || sig == SIGTRAP ? 0 : sig));
}

static int find(const char *name)
{
	DIR *d = opendir("/proc"); struct dirent *e; int r = 0;
	while (d && !r && (e = readdir(d))) {
		int p = atoi(e->d_name); char f[64], b[64] = "";
		if (p <= 0) continue;
		snprintf(f, sizeof f, "/proc/%d/comm", p);
		FILE *c = fopen(f, "r");
		if (c) { if (fgets(b, sizeof b, c)) b[strcspn(b, "\n")] = 0; fclose(c); }
		if (!strncmp(b, name, 15) && p != getpid()) r = p;
	}
	if (d) closedir(d);
	return r;
}

int main(int c, char **v)
{
	const char *name = "punktfunk-webos", *file = "/tmp/pf-crashwatch.txt"; int o, n = 0, warned = 0, crashed = 0; char p[64], l[200];
	while ((o = getopt(c, v, "n:o:")) != -1) {
		if (o == 'n') name = optarg; else if (o == 'o') file = optarg; else return 2;
	}
	if (!(rep = fopen(file, "w"))) { perror(file); return 1; }
	printf("waiting for %s. Start the app now if it is not running.\n", name);
	fflush(stdout);
	while (!(pid = find(name))) usleep(20000);
	snprintf(p, sizeof p, "/proc/%d/mem", pid);
	while (seize_all()) {}
	if ((memfd = open(p, O_RDONLY | O_LARGEFILE)) < 0) { perror(p); return 1; }
	FILE *f = fopen("/etc/starfish-release", "r");
	out("pf-crashwatch 1, TV %s", f && fgets(l, sizeof l, f) ? l : "unknown\n");
	if (f) fclose(f);
	out("watching %s (pid %d, %d threads). Start the stream now.\n", name, pid, ntids);
	for (;;) {
		int st; pid_t t = 0;
		for (int i = 0; i < ntids && !t; i++) if (tids[i].stopped) { t = tids[i].tid; st = tids[i].status; tids[i].stopped = 0; }
		if (!t && (t = waitpid(-1, &st, __WALL)) < 0) { if (errno == EINTR) continue; break; }
		if (WIFEXITED(st) || WIFSIGNALED(st)) {
			forget(t);
			if (t != pid) continue;
			if (WIFSIGNALED(st)) out("\nThe app was ended by signal %d (%s).\n", WTERMSIG(st), strsignal(WTERMSIG(st)));
			else out("\nThe app exited with code %d.\n", WEXITSTATUS(st));
			break;
		}
		thread(t);
		int sig = WSTOPSIG(st);
		int crash = sig == SIGSEGV || sig == SIGBUS || sig == SIGILL || sig == SIGFPE || sig == SIGABRT;
		if (!(st >> 16) && ((sig == SIGTRAP && warned++ < MAX_WARNINGS) || (crash && crashed++ < MAX_CRASHES))) {
			report(t, sig, ++n);
			if (n == 1 || crash) build_ids();
		}
		go_on(t, st);
	}
	out("Report: %s\n", file);
	return 0;
}
