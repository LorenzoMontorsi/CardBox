# Firmware

| File | Progetto | Licenza |
|------|----------|---------|
| `bios-256k.bin` | [SeaBIOS](https://www.seabios.org/) | LGPL-3.0 |
| `vgabios.bin` | SeaVGABIOS (ISA VGA) | LGPL-3.0 |
| `vgabios-stdvga.bin` | SeaVGABIOS (Bochs/QEMU VGA PCI) | LGPL-3.0 |
| `ovmf-x86_64-code.fd` | [OVMF / edk2](https://github.com/tianocore/edk2) (UEFI x86-64) | BSD-2-Clause-Patent |
| `ovmf-vars.fd` | OVMF: variabili UEFI vuote | BSD-2-Clause-Patent |

Binari precompilati presi da `pc-bios/` del repository QEMU
(https://gitlab.com/qemu-project/qemu). Il codice sorgente è disponibile su
https://github.com/coreboot/seabios e, per OVMF, su
https://github.com/tianocore/edk2 (file `edk2-x86_64-code.fd` ed `edk2-i386-vars.fd` di
QEMU 11.1; licenze complete, OpenSSL compreso, in `ovmf-licenses.txt`). CardBox li incorpora senza modificarli.
