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
