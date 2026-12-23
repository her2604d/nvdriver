/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_SRIOV_REVEAL_H
#define NV_RS_SRIOV_REVEAL_H

#include <linux/types.h>

struct pci_dev;

/* Verified GA10x / GA106 hidden PCIe capability & quirk offsets. */
#define NV_RS_GA10X_REBAR_CAP_OFF      0x0bb0
#define NV_RS_GA10X_SRIOV_CAP_OFF      0x0bcc
#define NV_RS_GA10X_ARI_CAP_OFF        0x0c14
#define NV_RS_GA10X_MSIX_CAP_OFF       0x00c8
#define NV_RS_GA10X_PRIV_MISC_1_OFF    0x041c
#define NV_RS_GA10X_HIDE_MSIX_CAP_BIT  (1U << 29)
#define NV_RS_GA10X_MAX_VFS            16U
#define NV_RS_GA10X_NON_ARI_MAX_VFS    4U

bool nv_rs_sriov_is_armed(void);
bool nv_rs_sriov_is_target_dev(const struct pci_dev *pdev);
int nv_rs_sriov_is_verified_reveal_target(const struct pci_dev *pdev);
int nv_rs_sriov_effective_limit(const struct pci_dev *pdev);
void nv_rs_sriov_maybe_unhide_msix(struct pci_dev *pdev);
int nv_rs_sriov_reveal_init(void);
void nv_rs_sriov_reveal_exit(void);

#endif
