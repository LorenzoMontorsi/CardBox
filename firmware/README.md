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
| `aavmf-code.fd` | edk2 ArmVirtQemu (UEFI ARM64), Debian `2025.02-8+deb13u1` | BSD-2-Clause-Patent |
| `aavmf-vars.fd` | edk2 ArmVirtQemu: variabili UEFI vuote | BSD-2-Clause-Patent |
| `aavmf-code-secure.fd` | edk2 ArmVirtQemu con Secure Boot, Debian `2025.02-8+deb13u1` | BSD-2-Clause-Patent |
| `aavmf-vars-secure.fd` | edk2 ArmVirtQemu: variabili con le chiavi di Secure Boot | BSD-2-Clause-Patent |

I file `aavmf-*` (solo per `cardbox-arm`, su Apple Silicon) sono `AAVMF_CODE.no-secboot.fd`,
`AAVMF_VARS.fd`, `AAVMF_CODE.secboot.fd` e `AAVMF_VARS.ms.fd` (gli ultimi due, con Secure Boot e le
chiavi di Microsoft, per le macchine Windows) del pacchetto Debian `qemu-efi-aarch64_2025.02-8+deb13u1_all.deb` (SHA256
`a00b2411a79c8aeafd95a7c868ac3cd1aab592f1af9fff965f02d81a625276ed`, dal file `Packages` firmato),
senza il riempimento finale che li porta a 64 MiB e per il resto non modificati.
Licenze complete in `aavmf-licenses.txt`; sorgenti nel pacchetto sorgente `edk2` di Debian.

```
86493b7dc94bb917347116c600e7e94c12ee9b295aef990bed00a101237e0d69  aavmf-code.fd
8b634c1e6bd11607850b69111f6c4dbd1583dbbd1460dac72dbacbdc1a4a130a  aavmf-vars.fd
bcba13e91a424db8e24736299aa94a7b196adc3ed8d63801423dbe9dfb0029c9  aavmf-code-secure.fd
e14ced26f405fde710077028628063d89ab551b14568cce627ac1985a838ecf1  aavmf-vars-secure.fd
```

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
