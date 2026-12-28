# ARM64 macOS on x86-64 Windows with OpenVMM and Stambha

The Windows launcher in this branch uses OpenVMM on WHP. It starts a
64-bit x86 machine with MSVM firmware and the hosted Stambha EFI. Stambha
translates the ARM guest. The OpenVMM PCI device connects the translated
guest's memory and interrupts to Reims vGPU.

The runtime sources are based on `1bb5bfecff132a50b269a23116fc6bf67cd74d21`.
The patches below preserve the separate source trees used for development.
Apply each patch once in a clean checkout of its own base with
`git apply --index`. Compare the output of `git write-tree` with the last
column before initializing submodules or building.

| Component and base | Patch | Resulting Git tree |
| --- | --- | --- |
| [Microsoft OpenVMM](https://github.com/microsoft/openvmm/commit/6575a1e6a854ec4193c90c4f416419b6e55bdce5) | [WHP, PCI graphics, input and storage](patches/openvmm.patch) | `d7b1a4df7302a940a1687bc1e4c4c83703b49ff3` |
| [Hosted Stambha](https://github.com/yxc0915/stambha/commit/082e26a54b8dd97797999c48163070e63793e959) | [EFI and device support](patches/stela-openvmm.patch) | `0942919c2f5be0ddc2f97490f0601b46574a9cc7` |
| [metal2vulkan](https://github.com/steelbrain/metal2vulkan/commit/0b0ac58eb0f69ed3b37007fbdf3b135a46f90699) | [Local graphics changes](patches/metal2vulkan.patch) | `2bb75bfc70fec9f35b35b51ff26541b2caee6498` |

The OpenVMM and Stambha trees correspond to local commits
`9ade37638e34dd128b27207937b954536eea9987` and
`0108a31fb9344742dcf9f68472388024aee649dc`. The metal2vulkan patch captures
the local working copy. Use a local Cargo source override for those crates
when reproducing that setup. This branch keeps the original Cargo pins.

The [runtime locator](../../crates/reims-ctl/src/install.rs) resolves
`openvmm.exe`, `openvmm-img.exe`, `MSVM.fd`, `stambha.efi` and the vGPU DLL.
Supply those artifacts separately. This is a source snapshot. A clean
end-to-end build and boot from this snapshot remain unverified.

The [Microsoft license](LICENSE.openvmm) covers the OpenVMM base.
The Stambha and metal2vulkan sources retain their respective licenses.
