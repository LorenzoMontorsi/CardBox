# CardBox: scaletta

Obiettivo: avviare la ISO di Linux Mint (e altri sistemi a 32 e 64 bit) come
in VirtualBox, su Windows, Linux e macOS, con host a 32 e 64 bit.

Legenda: ✅ fatto · 🔧 in corso · ⏳ da fare

## Fase 0: fondamenta ✅
- ✅ Registro VM, snapshot, clone, dischi raw/CBD
- ✅ Backend WHP (Windows), KVM (Linux), interprete x86 real mode (tutti)
- ✅ UART 16550, ATA PIO, CLI `cardbox`, GUI Slint, CI su 3 sistemi

## Fase 1: piattaforma PC e firmware ✅
Traguardo raggiunto: SeaBIOS si avvia su WHP, fa il boot El Torito della ISO
di Linux Mint 27 e il suo menu di avvio compare nella finestra della VM; la
tastiera lo comanda. Scegliendo "Start Linux Mint" il kernel a 64 bit parte
(si ferma più avanti per l'assenza di APIC/PCI: fase 2).
1. ✅ Host a 32 bit: `i686-pc-windows-msvc` (provato: interprete) e `i686-unknown-linux-gnu`
2. ✅ Mappa di memoria del PC: RAM bassa/alta (buco PCI sotto i 4 GB), ROM del BIOS a 0xFFFC0000 e copia sotto 1 MB
3. ✅ Firmware SeaBIOS + SeaVGABIOS (LGPL) incorporati, avvio dal vettore di reset F000:FFF0
4. ✅ Chipset: PIC 8259, PIT 8254, CMOS/RTC, porta 0x61, porta 0x92, i8042, debugcon 0x402, fw_cfg (0x510)
5. ✅ Interrupt: iniezione su WHP (finestra di interrupt) e KVM (`KVM_INTERRUPT`), sveglia da HLT, timer
6. ✅ MMIO e I/O stringa tramite l'emulatore di istruzioni di WHP (WinHvEmulation)
7. ✅ VGA modo testo (palette, cursore, lampeggio) e finestra VM `cardbox-vm` con tastiera PS/2
8. ✅ CD-ROM ATAPI sul canale IDE secondario, boot El Torito da ISO
9. ✅ Test a 32 bit: settore di boot in protected mode, avvio diretto e tramite BIOS
- ✅ Verificato anche su Linux con KVM (Ubuntu 26.04 in WSL2): test hardware, demo via SeaBIOS e menu della ISO di Mint

## Fase 2: avvio del kernel Linux ✅
Traguardo raggiunto: la live di Linux Mint 27 si avvia fino al login
(seriale e console testuale) in circa 30 secondi su WHP; verificato anche su
KVM (Ubuntu in WSL2).
1. ✅ Bus PCI (config space 0xCF8/0xCFC, reset 0xCF9): host bridge i440FX, PIIX3 ISA, PIIX3 IDE
2. ✅ Interrupt in modalità PIC 8259: l'APIC è nascosto nel CPUID (WHP: lista CPUID della partizione;
   KVM: CPUID e MSR APIC_BASE). Local APIC e IOAPIC veri passano alla fase 4, insieme a SMP
3. ✅ Memoria in GB (CMOS, buco PCI), orologio stabile: risoluzione del timer a 1 ms su Windows e
   recupero dei tick persi del PIT
4. ✅ DMA bus-master del PIIX (multiword DMA) per dischi e CD-ROM
- ✅ UART 16550A con IRQ4, FIFO e loopback (console seriale di Linux)
- ✅ I/O stringa (`rep ins/outs`) in blocco su WHP: un'uscita della VM per pagina invece che per elemento
- ✅ CLI `start --type "SECONDI:testo"` per digitare nel guest da script (es. modificare la riga di avvio)

## Fase 3: desktop grafico ⏳
Traguardo: Cinnamon live a schermo.
1. VGA grafica e VBE (Bochs dispi 0x1CE/0x1CF), framebuffer lineare
2. Dispositivo PCI "bochs-display" per il driver `bochs-drm`
3. Mouse PS/2, poi tablet USB per il puntatore assoluto
4. Finestra VM: scaling, cattura del mouse, scorciatoie (tasto host)

## Fase 4: VirtualBox completo ⏳
- Più vCPU (SMP), rete (NAT, e1000/virtio-net), audio
- Controller AHCI/virtio-blk, dischi più veloci
- Snapshot "a caldo" (stato della RAM e dei dispositivi)
- UEFI (OVMF)

## Fase 5: altri host ⏳
- macOS Intel: backend Hypervisor.framework
- Interprete: i386 completo (protected mode, paginazione), poi x86-64, per
  Apple Silicon e host a 32 bit senza virtualizzazione hardware
