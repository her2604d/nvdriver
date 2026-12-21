#define NV_RS_IRQ_HOST_FIXTURE
#include "irq_mock.h"
#include "../../kernel-open/nvidia/irq_adapter.c"
bool nv_rs_pci_get(struct nv_rs_pci*p){if(!p||p->refs<=0)return false;p->refs++;return true;}
void nv_rs_pci_put(struct nv_rs_pci*p){p->refs--;assert(p->refs>=1);}
struct device*nv_rs_pci_device(struct nv_rs_pci*p){return &p->pdev.dev;}
bool nv_rs_pci_is_removed(struct nv_rs_pci*p){return !p||p->removed;}
static struct nv_rs_irq *expected_retired;
struct ctx {int mask_error,post_sync_mask_error,unmask_error,top_result,masks,unmasks,tops,threads;bool remove_on_mask,remove_on_post_sync_mask;};
static int mask(void*x){struct ctx*c=x;c->masks++;if(c->remove_on_mask)expected_retired->pci->removed=true;if(c->post_sync_mask_error&&c->masks>=2){if(c->remove_on_post_sync_mask)expected_retired->pci->removed=true;int e=c->post_sync_mask_error;c->post_sync_mask_error=0;return e;}return c->mask_error;}
static int unmask(void*x){struct ctx*c=x;c->unmasks++;assert(requested_handlers>0);return c->unmask_error;}
static unsigned int top(void*x,unsigned int i){struct ctx*c=x;(void)i;c->tops++;return c->top_result;}
static void thread(void*x,unsigned int i){struct ctx*c=x;(void)i;c->threads++;}
static const struct nv_rs_irq_ops ops={mask,unmask,top,thread};
static void reset(void){assert(module_refs==0&&allocated_vectors==0&&requested_handlers==0);memset(handlers,0,sizeof(handlers));syncs=enables=disables=intx_disabled=0;attempt_count=rejected_modes=0;fail_alloc=0;fail_request=-1;vector_result=2;choose_mode=PCI_IRQ_MSIX;module_available=1;runtime_kthread=false;on_enable_irq=NULL;}
static void assert_armed_on_enable(int irq){struct handler*h=&handlers[irq-100];assert(h->used&&h->top(irq,h->cookie)==IRQ_WAKE_THREAD);}
static unsigned int retire_calls;

static void retire(void *owner)
{
    assert(owner == expected_retired);
    assert(requested_handlers == 0);
    assert(allocated_vectors == 1 && module_refs == 1);
    assert(expected_retired->pci->refs == 2);
    retire_calls++;
}

int main(void){unsigned tests=0;struct nv_rs_pci pci={.refs=1};struct ctx c={.top_result=NV_RS_IRQ_WAKE_THREAD};struct nv_rs_irq*irq=NULL;
 reset();assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));assert(c.masks==1&&pci.refs==2&&module_refs==1);assert(nv_rs_irq_vectors(irq)==2&&nv_rs_irq_mode(irq)==1);assert(handlers[0].top(100,handlers[0].cookie)==IRQ_NONE&&c.tops==0);assert(!nv_rs_irq_arm(irq)&&enables==2);assert(handlers[0].top(100,handlers[0].cookie)==IRQ_WAKE_THREAD);assert(handlers[0].thread(100,handlers[0].cookie)==IRQ_HANDLED&&c.threads==1);assert(nv_rs_irq_arm(irq)==-EBUSY);assert(!nv_rs_irq_close(irq)&&pci.refs==1&&disables==2);tests++;
 reset();fail_alloc=1;assert(nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq)==-ENOSPC&&!irq&&pci.refs==1);tests++;
 reset();fail_request=1;assert(nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq)==-EBUSY&&!irq&&requested_handlers==0&&syncs==1&&pci.refs==1);tests++;
 reset();c.mask_error=-EIO;assert(nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq)==-EIO&&!irq&&pci.refs==1);c.mask_error=0;tests++;
 reset();choose_mode=PCI_IRQ_LEGACY;vector_result=1;assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));assert(handlers[0].flags==IRQF_SHARED);assert(!nv_rs_irq_arm(irq)&&enables==0);assert(!nv_rs_irq_quiesce(irq)&&disables==0);assert(!nv_rs_irq_close(irq));tests++;
 reset();
 choose_mode = PCI_IRQ_MSI;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(nv_rs_irq_mode(irq) == NV_RS_IRQ_MSI);
 assert(!nv_rs_irq_arm(irq));
 expected_retired = irq;
 c.mask_error = -EIO;
 assert(nv_rs_irq_close_notify(irq, retire) == -EIO);
 assert(retire_calls == 0 && pci.refs == 2 && requested_handlers == 1 && module_refs == 1);
 c.mask_error = 0;
 assert(!nv_rs_irq_close_notify(irq, retire));
 assert(retire_calls == 1 && pci.refs == 1);
 tests++;
 reset();assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));c.unmask_error=-EIO;assert(nv_rs_irq_arm(irq)==-EIO&&enables==2&&disables==2);c.unmask_error=0;assert(!nv_rs_irq_arm(irq)&&enables==4);assert(!nv_rs_irq_close(irq));tests++;
 reset();assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));c.unmask_error=-EIO;c.mask_error=-EBUSY;assert(nv_rs_irq_arm(irq)==-EBUSY&&disables==0&&requested_handlers==2);c.unmask_error=c.mask_error=0;assert(!nv_rs_irq_close(irq));tests++;
 reset();assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));assert(!nv_rs_irq_arm(irq));pci.removed=true;assert(handlers[0].top(100,handlers[0].cookie)==IRQ_NONE);c.mask_error=-EIO;assert(!nv_rs_irq_close(irq));pci.removed=false;c.mask_error=0;tests++;
 reset();module_available=0;assert(nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq)==-ENODEV&&pci.refs==1);tests++;
 reset();assert(nv_rs_irq_prepare(&pci,0,4,&ops,&c,&irq)==-EINVAL);assert(nv_rs_irq_prepare(&pci,7,9,&ops,&c,&irq)==-EINVAL);assert(nv_rs_irq_prepare(&pci,7,4,&ops,NULL,&irq)==-EINVAL);tests++;
 reset();c.top_result=99;assert(!nv_rs_irq_prepare(&pci,7,4,&ops,&c,&irq));assert(!nv_rs_irq_arm(irq));assert(handlers[0].top(100,handlers[0].cookie)==IRQ_NONE);assert(!nv_rs_irq_close(irq));tests++;
 reset();
 vector_result = 8;
 assert(!nv_rs_irq_prepare_cold_pci(&pci, 1, 32, true, true, &ops, &c, &irq));
 assert(attempt_count == 1 && attempt_flags[0] == PCI_IRQ_MSIX);
 assert(attempt_min[0] == 8 && attempt_max[0] == 8);
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 rejected_modes = PCI_IRQ_MSIX | PCI_IRQ_MSI;
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare_cold_pci(&pci, 1, 4, true, true, &ops, &c, &irq));
 assert(attempt_count == 3);
 assert(attempt_flags[0] == PCI_IRQ_MSIX && attempt_min[0] == 4 && attempt_max[0] == 4);
 assert(attempt_flags[1] == PCI_IRQ_MSI && attempt_min[1] == 1 && attempt_max[1] == 1);
 assert(attempt_flags[2] == PCI_IRQ_LEGACY && attempt_min[2] == 1 && attempt_max[2] == 1);
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 fail_request = 1;
 assert(nv_rs_irq_prepare_cold_pci(&pci, 1, 2, true, true, &ops, &c, &irq) == -EBUSY);
 assert(attempt_count == 1 && !irq && !requested_handlers && !allocated_vectors);
 tests++;

 reset();
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare_cold_pci(&pci, 2, 4, true, true, &ops, &c, &irq));
 assert(attempt_count == 1 && attempt_flags[0] == PCI_IRQ_LEGACY);
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 assert(nv_rs_irq_prepare_cold_pci(&pci, 0, 4, true, false, &ops, &c, &irq) == -EIO);
 assert(attempt_count == 0 && !irq);
 tests++;

 reset();
 assert(!nv_rs_irq_register_cold_pci(&pci, 1, 2, true, true, &irq));
 assert(requested_handlers == 2 && nv_rs_irq_arm(irq) == -EOPNOTSUPP);
 assert(handlers[0].top(100, handlers[0].cookie) == IRQ_NONE);
 assert(handlers[0].thread(100, handlers[0].cookie) == IRQ_NONE);
 assert(enables == 0 && !nv_rs_irq_close(irq));
 assert(pci.refs == 1 && syncs >= 2);
 tests++;

 reset();
 assert(!nv_rs_irq_register_cold_pci(&pci, 1, 2, true, true, &irq));
 c.mask_error = -EIO;
 assert(nv_rs_irq_bind(irq, &ops, &c) == -EIO);
 assert(nv_rs_irq_arm(irq) == -EOPNOTSUPP && enables == 0);
 c.mask_error = 0;
 assert(!nv_rs_irq_bind(irq, &ops, &c));
 assert(nv_rs_irq_bind(irq, &ops, &c) == -EBUSY);
 c.top_result = NV_RS_IRQ_WAKE_THREAD;
 assert(!nv_rs_irq_arm(irq));
 assert(handlers[0].top(100, handlers[0].cookie) == IRQ_WAKE_THREAD);
 assert(handlers[0].thread(100, handlers[0].cookie) == IRQ_HANDLED);
 assert(!nv_rs_irq_close(irq) && pci.refs == 1);
 tests++;

 reset();
 fail_request = 1;
 assert(nv_rs_irq_register_cold_pci(&pci, 1, 2, true, true, &irq) == -EBUSY);
 assert(!irq && !requested_handlers && !allocated_vectors && pci.refs == 1);
 tests++;

 reset();
 runtime_kthread = true;
 choose_mode = PCI_IRQ_MSI;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(module_refs == 0 && pci.refs == 2 && requested_handlers == 1);
 assert(!nv_rs_irq_arm(irq));
 c.mask_error = -EIO;
 assert(nv_rs_irq_close(irq) == -EIO && module_refs == 1 && requested_handlers == 1);
 c.mask_error = 0;
 assert(!nv_rs_irq_close(irq) && module_refs == 0 && pci.refs == 1 && requested_handlers == 0);
 tests++;

 reset();
 runtime_kthread = true;
 choose_mode = PCI_IRQ_MSI;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(module_refs == 0 && pci.refs == 2 && requested_handlers == 1);
 assert(!nv_rs_irq_arm(irq));
 c.mask_error = -EIO;
 module_available = 0;
 assert(!nv_rs_irq_close(irq) && module_refs == 0 && pci.refs == 1 && requested_handlers == 0 && allocated_vectors == 0);
 c.mask_error = 0;
 tests++;

 reset();
 runtime_kthread = true;
 choose_mode = PCI_IRQ_LEGACY;
 vector_result = 1;
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(module_refs == 0 && pci.refs == 2 && requested_handlers == 1);
 assert(!nv_rs_irq_arm(irq));
 c.mask_error = -EIO;
 module_available = 0;
 assert(!nv_rs_irq_close(irq) && module_refs == 0 && pci.refs == 1 && requested_handlers == 0 && allocated_vectors == 0 && intx_disabled == 1 && disables == 0);
 c.mask_error = 0;
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 int masks = c.masks;
 c.mask_error = -EIO;
 assert(!nv_rs_irq_close_lost(irq));
 assert(c.masks == masks && disables == 2 && syncs >= 2);
 assert(pci.refs == 1 && requested_handlers == 0 && allocated_vectors == 0);
 c.mask_error = 0;
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 c.masks = 0;
 c.unmasks = 0;
 c.tops = 0;
 c.post_sync_mask_error = -EIO;
 on_enable_irq = assert_armed_on_enable;
 assert(nv_rs_irq_quiesce(irq) == -EIO);
 on_enable_irq = NULL;
 assert(c.masks == 2 && c.tops == 2 && c.unmasks == 1);
 assert(!nv_rs_irq_quiesce(irq));
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 expected_retired = irq;
 c.mask_error = -EIO;
 c.remove_on_mask = true;
 syncs = 0;
 disables = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(disables == 2 && syncs == 2);
 c.remove_on_mask = false;
 c.mask_error = 0;
 pci.removed = false;
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 assert(!nv_rs_irq_arm(irq));
 expected_retired = irq;
 c.masks = 0;
 c.unmasks = 0;
 c.post_sync_mask_error = -EIO;
 c.remove_on_post_sync_mask = true;
 syncs = 0;
 disables = 0;
 assert(!nv_rs_irq_quiesce(irq));
 assert(c.masks == 2 && c.unmasks == 0 && disables == 2 && syncs == 2);
 c.remove_on_post_sync_mask = false;
 pci.removed = false;
 assert(!nv_rs_irq_close(irq));
 tests++;

 reset();
 assert(!nv_rs_irq_prepare(&pci, 7, 4, &ops, &c, &irq));
 c.masks = 0;
 c.unmask_error = -EIO;
 c.post_sync_mask_error = -EBUSY;
 assert(nv_rs_irq_arm(irq) == -EBUSY);
 assert(enables == 2 && disables == 2 && syncs == 2 && c.masks == 2);
 c.unmask_error = 0;
 c.mask_error = -EBUSY;
 assert(nv_rs_irq_close(irq) == -EBUSY);
 assert(requested_handlers == 2 && allocated_vectors == 2 && pci.refs == 2);
 c.mask_error = 0;
 assert(!nv_rs_irq_close(irq));
 assert(requested_handlers == 0 && allocated_vectors == 0 && pci.refs == 1);
 tests++;

 reset();
 return tests == 28 ? 0 : 1;
}
