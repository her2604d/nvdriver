/* Actual PCIe extended-capability presence walk and DSN-capability helpers with
 * scripted config reads. This checks absence vs failed-header-read classification,
 * not kernel config-space locking or hardware. */
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;

#define PCI_CFG_SPACE_SIZE 256
#define PCIBIOS_SUCCESSFUL 0
#define PCIBIOS_UNSUPPORTED 0xffff
#define PCI_EXT_CAP_ID_DSN 0x0003
#define PCI_EXT_CAP_ID(header) ((header) & 0x0000ffffu)
#define PCI_EXT_CAP_NEXT(header) (((header) >> 20) & 0x0ffcu)

struct pci_bus { unsigned int number, domain; };
struct pci_dev {
    struct pci_bus *bus;
    bool pcie;
    int cfg_size;
};
struct device { struct pci_dev *pdev; };
struct nv_rs_pci {
    struct pci_dev *dev;
    struct pci_dev *bridge;
};

#define to_pci_dev(device) ((device)->pdev)

static bool pci_is_pcie(struct pci_dev *dev) { return dev && dev->pcie; }

static struct device endpoint_device;
static struct device *nv_rs_pci_device(struct nv_rs_pci *pci)
{
    if (!pci || !pci->dev)
        return NULL;
    endpoint_device.pdev = pci->dev;
    return &endpoint_device;
}

/* The bridge helper resolves its bridge through this fixed upstream-bridge walk;
 * its implementation is not under test here. */
static bool nv_rs_pci_upstream_bridge_ids(struct nv_rs_pci *pci,
                                          struct pci_dev **bridge_out,
                                          u64 *bdf, u64 *ids)
{
    if (!pci || !pci->bridge)
        return false;
    if (bridge_out)
        *bridge_out = pci->bridge;
    if (bdf)
        *bdf = 0x8000000000000000ull;
    if (ids)
        *ids = 0x1111000022220000ull;
    return true;
}

struct scripted_read {
    int pos;
    int result;
    u32 value;
};
static struct scripted_read scripted[16];
static int scripted_count, read_count;

static void reset_script(void)
{
    scripted_count = 0;
    read_count = 0;
}

static void script(int pos, int result, u32 value)
{
    assert(scripted_count < (int)(sizeof(scripted) / sizeof(scripted[0])));
    scripted[scripted_count++] = (struct scripted_read){pos, result, value};
}

static int pci_read_config_dword(struct pci_dev *dev, int where, u32 *val)
{
    int i;

    assert(dev != NULL && val != NULL);
    read_count++;
    for (i = 0; i < scripted_count; i++) {
        if (scripted[i].pos == where) {
            *val = scripted[i].value;
            return scripted[i].result;
        }
    }
    /* Any header read not explicitly scripted is a hard failure. */
    *val = 0xffffffffu;
    return PCIBIOS_UNSUPPORTED;
}

#include "dsn_capability_production.inc"

int main(void)
{
    struct pci_bus bus = {.number = 2, .domain = 0};
    struct pci_dev endpoint = {.bus = &bus, .pcie = true, .cfg_size = 4096};
    struct pci_dev bridge = {.bus = &bus, .pcie = true, .cfg_size = 4096};
    struct nv_rs_pci pci = {.dev = &endpoint, .bridge = &bridge};

    /* Non-PCIe devices have no PCIe extended capabilities. */
    endpoint.pcie = false;
    bridge.pcie = false;
    reset_script();
    assert(nv_rs_pci_dsn_capable(&pci) == 0);
    assert(nv_rs_pci_upstream_bridge_dsn_capable(&pci) == 0);
    assert(read_count == 0);
    endpoint.pcie = true;
    bridge.pcie = true;
    /* Reduced PCIe config space cannot prove DSN absence. */
    endpoint.cfg_size = PCI_CFG_SPACE_SIZE;
    bridge.cfg_size = PCI_CFG_SPACE_SIZE;
    reset_script();
    assert(nv_rs_pci_dsn_capable(&pci) == -1);
    assert(nv_rs_pci_upstream_bridge_dsn_capable(&pci) == -1);
    assert(read_count == 0);
    endpoint.cfg_size = 4096;
    bridge.cfg_size = 4096;

    /* Zero terminator at 0x100: a completed walk proves absence. */
    reset_script();
    script(0x100, PCIBIOS_SUCCESSFUL, 0);
    assert(nv_rs_pci_dsn_capable(&pci) == 0);
    assert(nv_rs_pci_ext_capability_present(&endpoint, PCI_EXT_CAP_ID_DSN) == 0);
    assert(read_count == 2);

    /* DSN entry in the chain is found for both endpoint and bridge. */
    reset_script();
    script(0x100, PCIBIOS_SUCCESSFUL, (0x140u << 20) | 0x0001u);
    script(0x140, PCIBIOS_SUCCESSFUL, (0x000u << 20) | PCI_EXT_CAP_ID_DSN);
    assert(nv_rs_pci_dsn_capable(&pci) == 1);
    assert(read_count == 2);
    reset_script();
    script(0x100, PCIBIOS_SUCCESSFUL, (0x140u << 20) | 0x0001u);
    script(0x140, PCIBIOS_SUCCESSFUL, (0x000u << 20) | PCI_EXT_CAP_ID_DSN);
    assert(nv_rs_pci_upstream_bridge_dsn_capable(&pci) == 1);
    assert(read_count == 2);

    /* Failed capability header read is not absence: callers get -1 (nonzero),
     * which classifies as DSN-capable/unreadable instead of absent. */
    reset_script();
    script(0x100, PCIBIOS_UNSUPPORTED, 0);
    assert(nv_rs_pci_ext_capability_present(&endpoint, PCI_EXT_CAP_ID_DSN) == -1);
    assert(nv_rs_pci_dsn_capable(&pci) == -1);
    assert(nv_rs_pci_upstream_bridge_dsn_capable(&pci) == -1);

    /* A later chain header read failure also reports unreadable, not absent. */
    reset_script();
    script(0x100, PCIBIOS_SUCCESSFUL, (0x180u << 20) | 0x0002u);
    script(0x180, PCIBIOS_UNSUPPORTED, 0);
    assert(nv_rs_pci_dsn_capable(&pci) == -1);
    assert(nv_rs_pci_upstream_bridge_dsn_capable(&pci) == -1);
    assert(read_count == 4);

    /* A completed chain without DSN is absent. */
    reset_script();
    script(0x100, PCIBIOS_SUCCESSFUL, (0x140u << 20) | 0x0002u);
    script(0x140, PCIBIOS_SUCCESSFUL, (0x000u << 20) | 0x0010u);
    assert(nv_rs_pci_dsn_capable(&pci) == 0);

    /* Cyclic next pointers terminate at the config-space-derived TTL bound;
     * exhausting the TTL without reaching the end of the chain is unreadable,
     * not proven absence. */
    reset_script();
    endpoint.cfg_size = PCI_CFG_SPACE_SIZE + 16;
    script(0x100, PCIBIOS_SUCCESSFUL, (0x100u << 20) | 0x0002u);
    assert(nv_rs_pci_dsn_capable(&pci) == -1);
    assert(read_count == 3);

    /* Missing bridge and missing endpoint are absent. */
    reset_script();
    endpoint.cfg_size = 4096;
    pci.dev = NULL;
    assert(nv_rs_pci_dsn_capable(NULL) == 0);
    assert(nv_rs_pci_dsn_capable(&pci) == 0);
    pci.dev = &endpoint;
    pci.bridge = NULL;
    assert(nv_rs_pci_upstream_bridge_dsn_capable(&pci) == 0);
    assert(read_count == 0);

    puts("PCIe DSN capability walk: absent/unreadable classification checks pass");
    return 0;
}
