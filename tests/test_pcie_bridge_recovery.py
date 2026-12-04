"""Offline failure injection for the Linux bridge and runtime-stop boundary."""

from pathlib import Path
import subprocess
import tempfile
import unittest

SOURCE = Path(__file__).resolve().parents[1] / "kernel-open/nvidia/gpu_owner.c"


def function(name):
    source = SOURCE.read_text()
    start = source.rfind("\n", 0, source.index(name + "(")) + 1
    brace = source.index("{", start)
    depth = 1
    end = brace + 1
    while depth:
        depth += (source[end] == "{") - (source[end] == "}")
        end += 1
    return source[start:end]


class LinuxRecoveryTests(unittest.TestCase):
    def compile_run(self, source):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            (path / "test.c").write_text(source)
            subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror",
                            str(path / "test.c"), "-o", str(path / "test")], check=True)
            subprocess.run([str(path / "test")], check=True)

    def test_bridge_gen6_and_failed_confirmation(self):
        self.compile_run(r'''
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <errno.h>
typedef uint32_t u32;
typedef uint16_t u16;
struct device { int unused; };
struct pci_dev { int unused; };
struct nv_rs_pci { int unused; };
static struct device device;
static struct pci_dev bridge;
static u32 capability = 6;
static u16 tls = 6;
static int cap_error, tls_error, readback_error, write_error, writes;
#define PCI_EXP_LNKCAP 1
#define PCI_EXP_LNKCTL2 2
#define PCI_EXP_LNKCAP_SLS 15
#define PCI_EXP_LNKCTL2_TLS 15
static struct device *nv_rs_pci_device(struct nv_rs_pci *p) { (void)p; return &device; }
static struct pci_dev *to_pci_dev(struct device *p) { (void)p; return &bridge; }
static struct pci_dev *pci_upstream_bridge(struct pci_dev *p) { return p; }
static bool pci_is_pcie(struct pci_dev *p) { (void)p; return true; }
static int pcie_capability_read_dword(struct pci_dev *p, int reg, u32 *v)
{ (void)p; (void)reg; *v = capability; return cap_error; }
static int pcie_capability_read_word(struct pci_dev *p, int reg, u16 *v)
{ (void)p; (void)reg; *v = tls; return tls_error || (writes && readback_error); }
static int pcie_capability_write_word(struct pci_dev *p, int reg, u16 v)
{ (void)p; (void)reg; if (write_error) return write_error; tls = v; writes++; return 0; }
''' + "\n".join(function(name) for name in (
            "nv_rs_pci_upstream_max_gen", "nv_rs_pci_upstream_get_target_gen",
            "nv_rs_pci_upstream_set_target_gen")) + r'''
int main(void) {
    struct nv_rs_pci pci;
    assert(nv_rs_pci_upstream_max_gen(&pci) == 6);
    assert(nv_rs_pci_upstream_get_target_gen(&pci) == 6);
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 3) == 0 && tls == 3);
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 6) == 0 && tls == 6);
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 7) == -EINVAL);
    capability = 7;
    assert(nv_rs_pci_upstream_max_gen(&pci) == ~0U);
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 3) == -EINVAL);
    capability = 6;
    cap_error = -EIO;
    assert(nv_rs_pci_upstream_max_gen(&pci) == ~0U);
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 3) == -EIO);
    cap_error = 0;
    writes = 0;
    readback_error = -EIO;
    assert(nv_rs_pci_upstream_set_target_gen(&pci, 3) == -EIO && tls == 3);
    return 0;
}
''')

    def test_parked_worker_failure_is_reported_after_stop(self):
        self.compile_run(r'''
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <errno.h>
struct nv_rs_gpu_owner {
    int key, runtime_error, runtime_ready, runtime_stopped, runtime_exit_error;
    int runtime_lock, runtime_wq, runtime_stop, runtime_clock_lock, runtime_clock_done;
    int runtime_clock_status;
    bool gp107, runtime_clock_available, runtime_clock_pending, runtime_fast_tick;
    void *pci, *runtime_task;
    bool runtime_parked, runtime_started, runtime_stopping, runtime_stop_req;
};
#define NV_RS_MAX_RUNTIME_OWNERS 1
static struct nv_rs_gpu_owner *nv_rs_runtime_owners[1];
static int runtime_owner_lock, first_open_error, warning_count;
static long wait_result = 1;
static int joined;
static bool quarantined;
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_store_release(p, v) (*(p) = (v))
#define dev_warn(...) (++warning_count)
static int nv_rs_gpu_first_open(int *key) { (void)key; return first_open_error; }
static void mutex_lock(int *lock) { (void)lock; }
static void mutex_unlock(int *lock) { (void)lock; }
static void complete(int *completion) { *completion = 1; }
static void complete_all(int *completion) { *completion = 1; }
static bool completion_done(int *completion) { return *completion != 0; }
static bool nv_rs_gp107_runtime_quarantined(void *pci) { (void)pci; return quarantined; }
static void report_runtime_stop_timeout(struct nv_rs_gpu_owner *owner)
{ (void)owner; warning_count++; }
static void wake_up(int *wq) { (void)wq; }
static int msecs_to_jiffies(int ms) { return ms; }
static long wait_for_completion_timeout(int *completion, int timeout)
{ (void)completion; (void)timeout; return wait_result; }
static long wait_for_completion_interruptible_timeout(int *completion, int timeout)
{ return wait_for_completion_timeout(completion, timeout); }
static void wait_for_completion(int *completion) { *completion = 1; joined++; }
''' + "\n".join(function(name) for name in (
            "runtime_kthread_fn", "reconcile_gp107_runtime_stop",
            "nv_rs_gpu_owner_gp107_runtime_retired", "request_runtime_stop",
            "stop_runtime_locked", "stop_runtime", "nv_rs_gpu_owner_runtime_stop")) + r'''
int main(void) {
    struct nv_rs_gpu_owner owner = { .runtime_parked = true, .runtime_started = true };
    first_open_error = -ETIMEDOUT;
    nv_rs_runtime_owners[0] = &owner;
    assert(runtime_kthread_fn(&owner) == 0);
    assert(owner.runtime_exit_error == -ETIMEDOUT && owner.runtime_stopped);
    assert(!owner.runtime_ready);
    nv_rs_gpu_owner_runtime_stop(&owner);
    assert(warning_count == 1 && !owner.runtime_stopping && !owner.runtime_started);
    owner.runtime_started = owner.runtime_parked = true;
    first_open_error = 0;
    assert(runtime_kthread_fn(&owner) == 0);
    nv_rs_gpu_owner_runtime_stop(&owner);
    assert(warning_count == 1 && owner.runtime_exit_error == 0);
    owner.runtime_started = true;
    wait_result = 0;
    nv_rs_gpu_owner_runtime_stop(&owner);
    assert(warning_count == 2 && owner.runtime_stopping);
    owner.gp107 = true;
    owner.runtime_started = owner.runtime_parked = true;
    owner.runtime_stopping = false;
    owner.runtime_stopped = 0;
    owner.runtime_task = &owner;
    owner.runtime_clock_available = owner.runtime_clock_pending = true;
    assert(!nv_rs_gpu_owner_runtime_stop(&owner));
    assert(owner.runtime_stopping && owner.runtime_parked);
    assert(!owner.runtime_clock_available && !owner.runtime_clock_pending);
    assert(owner.runtime_clock_status == 0x56 && owner.runtime_clock_done);
    wait_result = -EINTR;
    assert(stop_runtime_locked(&owner, false, true) == -EINTR);
    assert(owner.runtime_stopping);
    wait_result = 0;
    owner.runtime_task = NULL;
    assert(stop_runtime_locked(&owner, true, false) == 0);
    assert(joined == 1 && !owner.runtime_stopping && !owner.runtime_parked);
    quarantined = true;
    assert(!nv_rs_gpu_owner_runtime_stop(&owner));
    assert(nv_rs_gpu_owner_runtime_stop(NULL));
    return 0;
}
''')


if __name__ == "__main__":
    unittest.main()
