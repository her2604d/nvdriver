/* Compile-only oracle against exact shipped fixed-width headers. */
#include "nv-ioctl.h"
#include "nvos.h"
#define OFF(t,f) __builtin_offsetof(t,f)
const unsigned int compat_layout[] = {
 sizeof(void*),
 sizeof(nv_ioctl_xfer_t),_Alignof(nv_ioctl_xfer_t),OFF(nv_ioctl_xfer_t,ptr),
 sizeof(nv_ioctl_card_info_t),_Alignof(nv_ioctl_card_info_t),OFF(nv_ioctl_card_info_t,reg_address),OFF(nv_ioctl_card_info_t,minor_number),
 sizeof(NVOS00_PARAMETERS),_Alignof(NVOS00_PARAMETERS),OFF(NVOS00_PARAMETERS,status),
 sizeof(NVOS21_PARAMETERS),_Alignof(NVOS21_PARAMETERS),OFF(NVOS21_PARAMETERS,pAllocParms),OFF(NVOS21_PARAMETERS,paramsSize),OFF(NVOS21_PARAMETERS,status),
 sizeof(NVOS54_PARAMETERS),_Alignof(NVOS54_PARAMETERS),OFF(NVOS54_PARAMETERS,params),OFF(NVOS54_PARAMETERS,paramsSize),OFF(NVOS54_PARAMETERS,status),
 sizeof(NVOS64_PARAMETERS),_Alignof(NVOS64_PARAMETERS),OFF(NVOS64_PARAMETERS,pAllocParms),OFF(NVOS64_PARAMETERS,pRightsRequested),OFF(NVOS64_PARAMETERS,paramsSize),OFF(NVOS64_PARAMETERS,status),
 sizeof(nv_ioctl_rm_api_version_t),_Alignof(nv_ioctl_rm_api_version_t),
 sizeof(nv_ioctl_alloc_os_event_t),_Alignof(nv_ioctl_alloc_os_event_t),
 sizeof(nv_ioctl_free_os_event_t),_Alignof(nv_ioctl_free_os_event_t),
 /* RM_MAP_MEMORY, RM_UNMAP_MEMORY and RM_UPDATE_DEVICE_MAPPING_INFO. */
 sizeof(NVOS33_PARAMETERS),_Alignof(NVOS33_PARAMETERS),OFF(NVOS33_PARAMETERS,offset),
 OFF(NVOS33_PARAMETERS,length),OFF(NVOS33_PARAMETERS,pLinearAddress),OFF(NVOS33_PARAMETERS,status),OFF(NVOS33_PARAMETERS,flags),
 sizeof(NVOS34_PARAMETERS),_Alignof(NVOS34_PARAMETERS),OFF(NVOS34_PARAMETERS,pLinearAddress),OFF(NVOS34_PARAMETERS,status),OFF(NVOS34_PARAMETERS,flags),
 sizeof(NVOS56_PARAMETERS),_Alignof(NVOS56_PARAMETERS),OFF(NVOS56_PARAMETERS,pOldCpuAddress),OFF(NVOS56_PARAMETERS,pNewCpuAddress),OFF(NVOS56_PARAMETERS,status)
};
