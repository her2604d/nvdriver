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

bool nv_rs_pcie_gen2_unlock(void)
{
    return false;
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
