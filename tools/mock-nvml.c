/* A stand-in for NVIDIA's libnvidia-ml.so.1, to work on Chokepoint's GPU code
 * and screens without an NVIDIA card. It plays one GPU with a wandering load.
 *
 *   mkdir -p /tmp/mock && gcc -shared -fPIC -o /tmp/mock/libnvidia-ml.so.1 tools/mock-nvml.c -lm
 *   LD_LIBRARY_PATH=/tmp/mock target/release/chokepoint
 *
 * It follows the real library where that has caused bugs: the PCI info struct
 * is written in full (68 bytes), and listing processes answers
 * INSUFFICIENT_SIZE until the buffer is large enough.
 */
#include <math.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef unsigned int U;
typedef unsigned long long L;
typedef void *Dev;
typedef struct { char legacy[16]; U domain, bus, device, id, subsys; char bus_id[32]; } Pci;
typedef struct { U pid, pad; L mem; U gi, ci; } Proc;
typedef struct { U field, scope; long long ts, latency; U type, ret; union { double d; L ull; } v; } Field;

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}
/* 0..1, slowly wandering */
static double load(void) {
    double t = now();
    double v = 0.72 + 0.22 * sin(t / 5.0) + 0.10 * sin(t / 1.7) + 0.05 * sin(t * 2.3);
    return v < 0 ? 0 : v > 1 ? 1 : v;
}

int nvmlInit_v2(void) { return 0; }
int nvmlShutdown(void) { return 0; }
int nvmlSystemGetDriverVersion(char *s, U n) { strncpy(s, "simulated", n); return 0; }
int nvmlDeviceGetCount_v2(U *n) { *n = 1; return 0; }
int nvmlDeviceGetHandleByIndex_v2(U i, Dev *d) { *d = (Dev)1; return i ? 2 : 0; }
int nvmlDeviceGetName(Dev d, char *s, U n) { strncpy(s, "Simulated GPU", n); return 0; }
int nvmlDeviceGetUtilizationRates(Dev d, U *u) { u[0] = 100 * load(); u[1] = 55 * load(); return 0; }
int nvmlDeviceGetMemoryInfo(Dev d, L *m) { m[0] = 12ULL << 30; m[2] = (L)((5.5 + load()) * (1 << 30)); m[1] = m[0] - m[2]; return 0; }
int nvmlDeviceGetTemperature(Dev d, U s, U *t) { *t = 52 + 16 * load(); return 0; }
int nvmlDeviceGetPowerUsage(Dev d, U *p) { *p = 1000 * (40 + 210 * load()); return 0; }
int nvmlDeviceGetEnforcedPowerLimit(Dev d, U *p) { *p = 250000; return 0; }
int nvmlDeviceGetClockInfo(Dev d, U t, U *c) { *c = t == 2 ? 14000 : 2100 + 600 * load(); return 0; }
int nvmlDeviceGetCurrentClocksThrottleReasons(Dev d, L *r) { *r = load() > 0.97 ? 4 : 0; return 0; }
int nvmlDeviceGetPcieThroughput(Dev d, U k, U *v) { *v = 0; return 0; }
int nvmlDeviceGetNvLinkState(Dev d, U l, U *s) { return 3; /* NOT_SUPPORTED */ }
int nvmlDeviceGetPciInfo_v3(Dev d, Pci *p) {
    memset(p, 0, sizeof *p);
    strcpy(p->legacy, "0000:01:00.0");
    strcpy(p->bus_id, "00000000:01:00.0");
    return 0;
}
int nvmlDeviceGetFieldValues(Dev d, int n, Field *f) {
    static double last, tx, rx;
    double t = now();
    if (last == 0) last = t;
    rx += (t - last) * 3.1e9 * load();
    tx += (t - last) * 0.9e9 * load();
    last = t;
    for (int i = 0; i < n; i++) {
        f[i].type = 3;
        f[i].ret = 0;
        f[i].v.ull = f[i].field == 198 ? rx : tx;
    }
    return 0;
}
int nvmlDeviceGetComputeRunningProcesses_v3(Dev d, U *n, Proc *p) { *n = 0; return 0; }
int nvmlDeviceGetGraphicsRunningProcesses_v3(Dev d, U *n, Proc *p) {
    U have = *n;
    *n = 1;
    if (have < 1 || !p) return 7; /* INSUFFICIENT_SIZE */
    memset(p, 0, sizeof *p);
    p->pid = getpid();
    p->mem = 1ULL << 30;
    return 0;
}
