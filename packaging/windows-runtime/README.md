# ARM64 macOS on x86-64 Windows with QEMU and Stambha

This branch preserves the sources of `stambha-arm64-preview.4-test.1`.
QEMU runs an x86-64 machine under WHPX. The hosted Stambha EFI translates
the ARM guest. The virtual graphics device uses the hosted memory map.

The repository already includes the four Reims vGPU patches from
[the source manifest](provenance.json) on top of
`c3f40085662c5d85682df33ac62afc6e7e33a96f`. Use this checkout directly
for the library and guest driver. The original patches are retained for
verification and source packaging. Apply them only to a pristine base.

The [build notes](BUILD.md) describe the original source archive.
The [patch directory](patches/) and [packaging scripts](scripts/) are
included here. The source archive, binary payload and Apple installation
media are external inputs. The manifest records the original build's
checksums. A new build needs its own checksums.

| Component | Source and patch order |
| --- | --- |
| QEMU | Start at the `vendor/qemu` commit `e117172b`. Apply only `0001-qemu-stambha-hosted-graphics.patch` in that repository. |
| Stambha | Start at [the imported v0.6.2 tree](https://github.com/yxc0915/stambha/commit/485509a41e5fc1129eda257e3c5f0da6eeb77302). Apply `stela-v062-hosted.patch` followed by `stambha-mailbox-fastpath.patch` to recover the `e8cb516b` tree. |
| EFI | Apply the boot logo, wire v3 and IPSW repair patches in numerical order to that tree. Apply `linux-stela-worktree.patch` separately in the pinned Linux source. |
| Installer | Use a separate copy of the `e8cb516b` tree with `0001-file-backed-hosted-install.patch`. |
| Host CLI | Build [stambha-engine](https://github.com/yxc0915/stambha/commit/5e3d6f76266de89df321e6f16f7305e523c242c2) separately. |

This preview includes the EFI repair for IPSW transfers and AMD memory
attributes. Clean-disk installation and AMD hardware validation are pending.
