"""QEMU acceleration options for the software EDU and desktop guests."""
import os
import pwd


def qemu_command() -> list[str]:
    accelerator = os.environ.get("NV_RS_VM_ACCEL", "kvm")
    if accelerator == "tcg":
        return ["qemu-system-x86_64", "-machine", "q35,accel=tcg", "-cpu", "max"]
    if accelerator != "kvm":
        raise SystemExit(f"invalid NV_RS_VM_ACCEL={accelerator!r}: expected kvm or tcg")

    qemu = ["qemu-system-x86_64"]
    if not os.access("/dev/kvm", os.R_OK | os.W_OK):
        user = pwd.getpwuid(os.getuid()).pw_name
        qemu = ["sudo", "-n", "-u", user, "-g", "kvm", *qemu]
    return [*qemu, "-machine", "q35,accel=kvm", "-cpu", "host"]
