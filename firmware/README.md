# Firmware

| File | Progetto | Licenza |
|------|----------|---------|
| `bios-256k.bin` | [SeaBIOS](https://www.seabios.org/) | LGPL-3.0 |
| `vgabios.bin` | SeaVGABIOS (ISA VGA) | LGPL-3.0 |
| `vgabios-stdvga.bin` | SeaVGABIOS (Bochs/QEMU VGA PCI) | LGPL-3.0 |
| `ovmf-x86_64-code.fd` | [OVMF / edk2](https://github.com/tianocore/edk2) `edk2-stable202508.01` (UEFI x86-64) | BSD-2-Clause-Patent |
| `ovmf-ia32-code.fd` | OVMF / edk2 `edk2-stable202508.01` (UEFI a 32 bit) | BSD-2-Clause-Patent |
| `ovmf-vars.fd` | OVMF: variabili UEFI vuote | BSD-2-Clause-Patent |
| `ovmf-vars-secure.fd` | OVMF: variabili con le chiavi di Secure Boot | BSD-2-Clause-Patent |

SeaBIOS e SeaVGABIOS sono i binari di `pc-bios/` del repository QEMU
(https://gitlab.com/qemu-project/qemu), non modificati; il codice sorgente è su
https://github.com/coreboot/seabios.

**Limite di sicurezza:** senza SMM le variabili di Secure Boot non sono protette da un guest già
compromesso. Le versioni recenti di edk2 (provata `edk2-stable202611`) si fermano di proposito
all'avvio con questa configurazione, e non contengono più `OvmfPkgIa32.dsc`: per questo si usa la
`202508.01`. Passare a una versione più nuova richiede SMM e il chipset Q35.

OVMF è compilato dai sorgenti di edk2, con una sola modifica per NASM 3 (la stessa di edk2: in
`ExceptionHandlerAsm.nasm` per X64 `push strict dword` diventa `push strict qword`), perché le versioni già pronte con
Secure Boot richiedono SMM e il chipset Q35 (licenze complete, OpenSSL compreso, in
`ovmf-licenses.txt`):

```sh
build -a X64 -p OvmfPkg/OvmfPkgX64.dsc -b DEBUG -t GCC -D FD_SIZE_4MB \
  -D SECURE_BOOT_ENABLE=TRUE -D TPM2_ENABLE=TRUE -D TPM1_ENABLE=FALSE \
  -D BUILD_SHELL=FALSE -D NETWORK_IP6_ENABLE=TRUE \
  -D NETWORK_TLS_ENABLE=FALSE -D NETWORK_HTTP_BOOT_ENABLE=TRUE \
  -D NETWORK_ALLOW_HTTP_CONNECTIONS=TRUE
# a 32 bit: -a IA32 -p OvmfPkg/OvmfPkgIa32.dsc
```

Le chiavi (PK creata per CardBox e non conservata, KEK e db di Microsoft 2011 e 2023, dbx dal
pacchetto `ovmf-generic` di Ubuntu) sono aggiunte con `virt-fw-vars`:

```sh
virt-fw-vars -i ovmf-vars.fd -o ovmf-vars-secure.fd --enroll-generate "CardBox VM Platform Key" \
  --microsoft-db all --microsoft-kek all --set-dbx dbx.auth --sb
```
