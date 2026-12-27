#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/* Host adapters for the kernel-unit tests on this base. */
void nv_rs_bringup_note(void *pci, uint32_t code, uint32_t value)
{
    (void)pci;
    (void)code;
    (void)value;
}

int nv_rs_pci_upstream_set_target_gen(void *pci, uint32_t target_gen)
{
    (void)pci;
    (void)target_gen;
    return 0;
}

bool nv_rs_pci_bdf(void *pci, uint16_t *domain, uint8_t *bus, uint8_t *dev, uint8_t *func)
{
    (void)pci;
    *domain = 0;
    *bus = 0;
    *dev = 0;
    *func = 0;
    return true;
}

uint32_t nv_rs_force_pcie_gen(void)
{
    return 0;
}

size_t nv_rs_force_pcie_gen_map_copy(uint8_t *out, size_t cap)
{
    (void)out;
    (void)cap;
    return 0;
}

void nv_rs_os_busy_us(uint32_t microseconds)
{
    (void)microseconds;
}

size_t nv_rs_gpu_registry_lock(void)
{
    return 0;
}

void nv_rs_gpu_registry_unlock(size_t flags)
{
    (void)flags;
}

/* Host stubs for the kernel paths exercised by the RM API engine register tests. */
void nv_rs_uvm_kvfree(void *ptr)
{
    (void)ptr;
}

void *nv_rs_uvm_kvzalloc(size_t size)
{
    (void)size;
    return NULL;
}

void nv_rs_rmapi_kvfree(void *ptr)
{
    (void)ptr;
}

void *nv_rs_rmapi_kvzalloc(size_t size)
{
    (void)size;
    return NULL;
}

uint32_t nv_rs_gp10x_mclk_p0(void)
{
    return 0;
}

size_t nv_rs_gp10x_mclk_p0_map_copy(uint8_t *out, size_t cap)
{
    (void)out;
    (void)cap;
    return 0;
}

/* The runtime GR reset as RC sees it: what nv_rs_runtime_request_gr_reset answers and whether
 * a reset is in flight. Per thread (the unit tests run in parallel); the default answers -95
 * (no reset available) and not in flight. */
static _Thread_local int test_gr_reset_rc = -95;
static _Thread_local int test_gr_reset_wait_rc = -95;
static _Thread_local bool test_gr_reset_in_flight;
static _Thread_local uint32_t test_gr_reset_seq;
static _Thread_local uint32_t test_gr_reset_done_seq;
static _Thread_local int test_gr_reset_done_rc;
static _Thread_local uint32_t test_gr_poll_count;

void nv_rs_test_set_gr_reset(int rc, bool in_flight)
{
    test_gr_reset_rc = rc;
    test_gr_reset_wait_rc = rc;
    test_gr_reset_in_flight = in_flight;
}

void nv_rs_test_set_gr_reset_wait(int rc)
{
    test_gr_reset_wait_rc = rc;
}

void nv_rs_test_set_gr_reset_seq(uint32_t seq, uint32_t done_seq, int done_rc)
{
    test_gr_reset_seq = seq;
    test_gr_reset_done_seq = done_seq;
    test_gr_reset_done_rc = done_rc;
}

void nv_rs_test_clear_gr_reset_polls(void)
{
    test_gr_poll_count = 0;
}

uint32_t nv_rs_test_gr_reset_polls(void)
{
    return test_gr_poll_count;
}

int nv_rs_runtime_request_gr_reset(void *pci)
{
    (void)pci;
    return test_gr_reset_rc;
}

bool nv_rs_runtime_gr_reset_in_flight(void *pci)
{
    (void)pci;
    return test_gr_reset_in_flight;
}

uint32_t nv_rs_runtime_gr_reset_seq(void *pci)
{
    (void)pci;
    return test_gr_reset_seq;
}

bool nv_rs_runtime_gr_reset_outcome(void *pci, uint32_t seq, int *rc, bool *superseded)
{
    (void)pci;
    *superseded = false;
    if (seq == 0)
        return false;
    if (test_gr_reset_done_seq == seq) {
        *rc = test_gr_reset_done_rc;
        return true;
    }
    *superseded = test_gr_reset_seq != seq;
    return false;
}

int nv_rs_runtime_wait_gr_reset(void *pci, uint32_t seq, unsigned int timeout_ms)
{
    (void)pci;
    (void)seq;
    (void)timeout_ms;
    return test_gr_reset_wait_rc;
}

bool nv_rs_runtime_clock_mmio_allowed(void *pci)
{
    (void)pci;
    return true;
}

void nv_rs_rmapi_pgraph_rc_request_poll(uint32_t gpu_id)
{
    (void)gpu_id;
    test_gr_poll_count++;
}

/* Kernel stub for the paths `rc_clear_engine_faults` reaches when driven by the mock engine:
 * live IRQ binding/arming is disabled in host tests, and the ga10x event hooks are no-ops. */
bool nv_rs_live_pci_irq(void)
{
    return false;
}

int nv_rs_irq_bind(void *irq, const void *ops, void *context)
{
    (void)irq;
    (void)ops;
    (void)context;
    return -5;
}

int nv_rs_irq_arm(void *irq)
{
    (void)irq;
    return -5;
}

int nv_rs_irq_quiesce(void *irq)
{
    (void)irq;
    return -5;
}

int nv_rs_pci_read32_irq(void *pci, uint64_t offset, uint32_t *value)
{
    (void)pci;
    (void)offset;
    *value = 0;
    return 0;
}

int nv_rs_pci_write32_irq(void *pci, uint64_t offset, uint32_t value)
{
    (void)pci;
    (void)offset;
    (void)value;
    return 0;
}

void nv_rs_ga10x_note(void *pci, const uint8_t *what, uint64_t a, uint64_t b, uint64_t c,
                      uint64_t d)
{
    (void)pci;
    (void)what;
    (void)a;
    (void)b;
    (void)c;
    (void)d;
}

void nv_rs_os_sleep_us(uint32_t microseconds)
{
    (void)microseconds;
}

bool nv_rs_ga10x_events_enabled(void)
{
    return false;
}

int nv_rs_rmapi_engine_events(uint32_t gpu, uint32_t mask)
{
    (void)gpu;
    (void)mask;
    return 0;
}

void nv_rs_rmapi_engine_events_later(void)
{
}

void nv_rs_rmapi_engine_events_now(void)
{
}
