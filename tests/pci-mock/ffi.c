#define NV_RS_PCI_HOST_FIXTURE
#define NV_RS_PCI_MOCK_FALCON
#define NV_RS_PCI_MOCK_MMIO_DWORDS (0x10b000/4)
#include "../../kernel-open/nvidia/pci_adapter.c"
static struct pci_driver own_driver={"nvidia_rs"},foreign_driver={"other"};
static struct pci_dev owner,target;
void *nv_rs_fixture_owner(void)
{
 assert(allocations==0);
 owner=(struct pci_dev){.driver=&own_driver,.vendor=0x10de,.class=0x030200,.references=1,.start=0x100000,.length=sizeof mmio,.flags=IORESOURCE_MEM};
 target=(struct pci_dev){.driver=&foreign_driver,.domain=INT_MAX,.bus=255,.slot=31,.function=7,.references=1};
 fail_at=0;lookup_calls=0;lookup_gets=0;lookup_puts=0;mmio_reads=0;mmio_writes=0;config_reads=0;config_read_error=0;memset(config_space,0,sizeof config_space);
 lookup_device=&target;current=&owner;(void)current;return &owner;
}
void nv_rs_fixture_command_read_error(int error) { owner.command_read_error = error; }
bool nv_rs_fixture_bus_master_enabled(void) { return owner.master; }
unsigned int nv_rs_fixture_bus_master_clears(void) { return owner.master_clears; }
u32 nv_rs_fixture_queries(void){return lookup_calls;}
bool nv_rs_fixture_balanced(void){return target.references==1&&lookup_gets==lookup_puts;}
bool nv_rs_fixture_clean(void){return !allocations&&owner.references==1&&!owner.enables&&!owner.region&&!owner.mappings;}
bool nv_rs_fixture_no_access(void){return !mmio_reads&&!mmio_writes&&!target.enables&&!target.region&&!target.mappings&&!target.master&&target.driver==&foreign_driver;}
void nv_rs_fixture_disconnect_target(void){target.disconnected=true;}

void nv_rs_fixture_config(u32 offset,u32 value,int error){assert(offset<=0xffc&&!(offset&3));config_space[offset/4]=value;config_read_error=error;}
u32 nv_rs_fixture_config_reads(void){return config_reads;}
void nv_rs_fixture_set_pending(u32 value){mmio[0x9100/4]=value;}
u32 nv_rs_fixture_pending(void){return mmio[0x9100/4];}
void nv_rs_fixture_set_timer(u32 lo,u32 hi)
{
 mmio[0x9400/4]=lo;
 mmio[0x9410/4]=hi;
}
u32 nv_rs_fixture_alarm(void){return mmio[0x9420/4];}
u32 nv_rs_fixture_countdown(void){return mmio[0x9428/4];}
u32 nv_rs_fixture_reads(void){return mmio_reads;}
u32 nv_rs_fixture_writes(void){return mmio_writes;}
u32 nv_rs_fixture_lock_state(struct nv_rs_pci *p)
{
 return (p->timer_irq.held ? 1 : 0) | (p->fifo_irq.held ? 2 : 0) |
        (p->fifo_context_irq.held ? 4 : 0);
}
u32 nv_rs_fixture_context_word(u32 offset)
{
 assert(offset==0x2270||offset==0x2274);
 return mmio[offset/4];
}
void nv_rs_fixture_pmu_mutex_setup(void)
{
 mmio[0x10a5a0/4]=0;
 mmio[0x10a488/4]=0x42;
 mmio[0x10a48c/4]=0xbacd0099;
}
u32 nv_rs_fixture_pmu_mutex_owner(void){return mmio[0x10a5a0/4];}
u32 nv_rs_fixture_pmu_return_id(void){return mmio[0x10a48c/4];}
bool nv_rs_clock_store_process_context(void){return true;}
void *nv_rs_clock_store_alloc(size_t bytes){return kzalloc(bytes,GFP_KERNEL);}
int nv_rs_clock_store_free(void *data){kfree(data);return 0;}

static struct nv_rs_pci *falcon_owner;
static u32 falcon_frame[11];
static u32 falcon_runtime[7];
static u32 falcon_response[4];

void nv_rs_fixture_pmu_init_setup(struct nv_rs_pci *pci)
{
    falcon_owner = pci;
    mmio[0x100 / 4] = 1U << 24;
    mmio[0x10a000 / 4] = 0;
    mmio[0x10a004 / 4] = 0;
    mmio[0x10a008 / 4] = 0xff;
    mmio[0x10a018 / 4] = 0x40;
    mmio[0x10a01c / 4] = 0x40;
    mmio[0x10a094 / 4] = 0;
    mmio[0x10a4c8 / 4] = 0x3030;
    mmio[0x10a268 / 4] = 0x40;
    mmio[0x10a4cc / 4] = 0x3000;
    mmio[0x10a804 / 4] = 0x20;
    mmio[0x10a824 / 4] = 0x20;
    memset(falcon_frame, 0, sizeof falcon_frame);
    falcon_frame[0] = 0x290f;
    falcon_frame[5] = 0x00300020;
    falcon_frame[6] = 0x40;
    falcon_frame[8] = 0x00800400;
}

u32 nv_rs_fixture_pmu_irq_set(void)
{
    return mmio[0x10a000 / 4];
}

u32 nv_rs_fixture_pmu_irq_clear(void)
{
    return mmio[0x10a004 / 4];
}

u32 nv_rs_fixture_pmu_init_finish(void)
{
    assert(falcon_owner && !falcon_owner->pmu_dmem_irq.held);
    falcon_owner = NULL;
    return mmio[0x10a4cc / 4];
}

void nv_rs_fixture_pmu_reply_setup(struct nv_rs_pci *pci, u32 sequence)
{
    falcon_owner = pci;
    mmio[0x10a4c8 / 4] = 0x6c;
    mmio[0x10a4cc / 4] = 0x50;
    memset(falcon_runtime, 0, sizeof falcon_runtime);
    falcon_runtime[0] = 0x1802;
    falcon_runtime[1] = 0x040f00;
    falcon_runtime[5] = 0x100 | sequence;
    falcon_runtime[6] = 0x0403;
    falcon_response[0] = 0x44331002;
    falcon_response[1] = 0x00003500;
    falcon_response[2] = 0x12345678;
    falcon_response[3] = 0xdeadbeef;
}

void nv_rs_fixture_pmu_consume_commands(void)
{
    mmio[0x10a824 / 4] = mmio[0x10a804 / 4];
}

static u32 nv_rs_fixture_mmio_read(const u32 *address)
{
    u32 *control = &mmio[0x10a1c0 / 4];
    if (falcon_owner && (address == &mmio[0x10a268 / 4] || address == &mmio[0x10a4cc / 4] ||
                         address == &mmio[0x10a4c8 / 4] || address == &mmio[0x10a804 / 4] ||
                         address == &mmio[0x10a824 / 4]))
        assert(falcon_owner->pmu_dmem_irq.held);
    if (falcon_owner && address == &mmio[0x10a1c4 / 4]) {
        u32 offset = *control & 0xffff;
        assert(falcon_owner->pmu_dmem_irq.held && (*control >> 16) == 0x200);
        *control += 4;
        if (offset >= 0x50 && offset < 0x50 + sizeof falcon_runtime)
            return falcon_runtime[(offset - 0x50) / 4];
        if (offset >= 0x400 && offset < 0x400 + sizeof falcon_response)
            return falcon_response[(offset - 0x400) / 4];
        assert(offset >= 0x3000 && offset - 0x3000 < sizeof falcon_frame);
        return falcon_frame[(offset - 0x3000) / 4];
    }
    return *address;
}
