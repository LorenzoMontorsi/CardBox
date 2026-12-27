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
Traguardo raggiunto: la live di Linux Mint 27 arriva a graphical.target in
circa 30 secondi e si spegne in modo pulito col pulsante ACPI, su WHP e su
KVM (Ubuntu in WSL2). Tutto è hardware PC standard, non specifico di Linux:
l'obiettivo sono tutti i sistemi guest (Windows, BSD, DOS...).
1. ✅ Bus PCI (config space 0xCF8/0xCFC, reset 0xCF9): host bridge i440FX, PIIX3 ISA, PIIX3 IDE
2. ✅ Local APIC emulato dall'hypervisor (WHP: modalità xAPIC; KVM: "split irqchip") e IOAPIC
   82093AA in CardBox; il PIC 8259 resta per il firmware e la modalità legacy (ExtINT). Senza
   supporto dell'hypervisor l'APIC viene nascosto nel CPUID e si lavora col solo PIC
3. ✅ ACPI: tabelle RSDP/RSDT/FADT/FACS/MADT e DSDT (AML generato: bridge PCI, dispositivi ISA,
   `\_S5`) passate a SeaBIOS via fw_cfg ("etc/table-loader"); registri PM1 e PM timer a
   3,579545 MHz; pulsante di accensione (SCI) e spegnimento pulito del guest (S5). Necessario
   anche per i guest Windows
4. ✅ Memoria in GB (CMOS, buco PCI), orologio stabile: risoluzione del timer a 1 ms su Windows e
   recupero dei tick persi del PIT
5. ✅ DMA bus-master del PIIX (multiword DMA) per dischi e CD-ROM
- ✅ UART 16550A con IRQ4, FIFO e loopback (console seriale di Linux)
- ✅ I/O stringa (`rep ins/outs`) in blocco su WHP: un'uscita della VM per pagina invece che per elemento
- ✅ CLI `start --type "SECONDI:testo"` per digitare nel guest da script (es. modificare la riga di avvio)
- ✅ CLI `start --power-button SECONDI`: preme il pulsante ACPI (spegnimento pulito)

## Fase 3: desktop grafico ⏳
Traguardo: Cinnamon live a schermo. ✅ raggiunto (WHP e KVM)
1. ✅ VGA standard Bochs/QEMU su PCI (1234:1111): VBE dispi 0x1CE/0x1CF, framebuffer
   lineare da 16 MiB sul BAR0 (regione di memoria spostabile, rimappata da WHP/KVM),
   SeaVGABIOS stdvga, modo 13h; Linux usa `bochs-drm`
2. ✅ Mouse PS/2 (IntelliMouse) e tablet USB HID su UHCI PIIX3 per il puntatore assoluto;
   IRQ PCI tramite PIRQ del PIIX3 e `_PRT` ACPI
3. ✅ Modi VGA planari (16 colori come 12h, 256 colori non concatenati "mode X"): la
   finestra 0xA0000 viene intercettata solo in questi modi, con piani, latch, modi di
   lettura/scrittura, set/reset, rotazione e bit mask
4. ✅ Finestra VM: pulsante "Arresta" (pulsante di accensione ACPI), puntatore assoluto
5. ⏳ Finestra bancata VBE, modi CGA 4-6, scorciatoie (tasto host), cattura del mouse per il PS/2

## Fase 4: VirtualBox completo ⏳
1. ✅ Impostazioni per ogni macchina, come in VirtualBox (manager e CLI): generale,
   sistema (RAM, CPU, accelerazione, firmware, ordine di avvio), schermo (VRAM),
   archiviazione (dischi su 3 posizioni IDE: scegli, crea, rimuovi; ISO), rete
   (4 schede, NAT/non connessa, MAC, inoltro delle porte), USB (tablet), porta seriale
2. ✅ Scheda di rete Intel e1000 (82540EM, checksum offload, TSO) e NAT in modalità utente
   (ARP, DHCP, DNS con il resolver dell'host, TCP con smoltcp, UDP, ping del gateway, inoltro delle porte)
3. ✅ Più vCPU (SMP): un thread per processore, avvio delle AP via INIT/SIPI nell'APIC
   dell'hypervisor, topologia CPUID per ogni vCPU, MADT e processori ACPI
4. ✅ Ping verso Internet attraverso la NAT (IcmpSendEcho su Windows, socket ICMP
   non privilegiati su Linux/macOS)
5. ✅ Rete interna tra macchine (come "Rete interna" di VirtualBox), senza privilegi
6. ✅ Controller SATA AHCI (Intel ICH9) per macchina: LBA48, NCQ, CD ATAPI, boot dal BIOS
7. ✅ virtio-net e virtio-blk (trasporto PCI legacy 0.9.5, boot da virtio-blk con SeaBIOS)
8. ✅ Salvataggio dello stato e snapshot a caldo (WHP e KVM): RAM, registri e APIC
   di ogni vCPU, stato di tutti i dispositivi; "Salva stato" e "Snapshot" nella
   finestra della VM, ripresa automatica all'avvio, "Scarta stato" nel manager
9. ✅ UEFI a 64 bit (OVMF) per macchina: flash CFI con variabili persistenti (anche in
   snapshot e cloni), funzione PIIX4 PM, ordine di avvio via fw_cfg per IDE, SATA e virtio
10. ✅ Dischi differenziali: snapshot senza copie (anche a macchina accesa), catene,
   fusione quando si elimina uno snapshot
11. ✅ Secure Boot e TPM 2.0 per macchina, UEFI a 32 bit: OVMF compilato da edk2, chiavi
   aggiunte e tolte senza perdere le voci di avvio, TPM in Rust puro (`cardbox-tpm`)
   provato con tpm2-tools
12. ✅ Risoluzione del monitor per macchina (EDID nel BAR2 della scheda video), immagine
   ridimensionata senza sgranare, schermo intero
13. ✅ Windows 10 (32 bit, BIOS) e Windows 11 (UEFI, Secure Boot, TPM) installati da zero:
   comandi dei dischi in parallelo ai processori, linee di interrupt PCI, sospensione e
   risveglio del controller USB, topologia dei processori AMD, orologio in ora locale
14. ✅ Tastiera: al sistema ospite arrivano i tasti fisici, con qualsiasi layout
15. ✅ Audio: Intel HD Audio (ICH6) con i driver già presenti nei sistemi, uscita e microfono
   sui dispositivi dell'host (WASAPI, ALSA, Core Audio) aperti solo quando servono
16. ✅ Tabelle SMBIOS (marca, modello, UUID, processori e memoria) con BIOS e UEFI; interfaccia
   di presenza fisica del TPM (`_DSM`), senza cui Windows 11 segnava errori nel registro
17. ✅ Barra della finestra VM con icone e menu, a scomparsa a schermo intero
18. ✅ virtio 1.0 con MSI-X ed EVENT_IDX accanto all'interfaccia legacy (dispositivi "transitional")
19. ✅ CD "Guest Additions": driver virtio-win firmati da Microsoft (BSD) e agente per Windows,
   inseriti dal menu della finestra a macchina accesa (con avviso di cambio disco al guest)
20. ✅ Appunti condivisi (testo), spenti di norma, per direzione: porta virtio-serial e protocollo
   degli agenti SPICE, quindi in Linux basta il pacchetto `spice-vdagent`
21. ✅ Gli orologi del guest si fermano mentre si salva lo stato o si fa uno snapshot, tutti nello
   stesso istante (TSC, PIT, timer ACPI, audio, USB): niente salti né watchdog alla ripresa
22. ✅ virtio-gpu sopra la VGA standard: la risoluzione segue la finestra (Mint, Windows 10 a 32 bit
   con BIOS, Windows 11 con UEFI e Secure Boot), anche dopo la ripresa di uno stato salvato
23. ✅ Cartelle condivise (virtio-fs, con un server FUSE proprio) e Setup grafico delle Guest
   Additions per Windows e Linux, un solo file senza runtime da installare
24. ✅ Rete NAT con nome: le macchine si vedono tra loro *e* vanno su Internet, un indirizzo a testa
25. 🔧 Solo-host e con-ponte con scheda di rete virtuale TAP sull'host.
   - **Solo-host**: fatto su Windows (driver firmato `tap-windows6` di OpenVPN, impacchettato e
     installato all'occorrenza) e su Linux (`/dev/net/tun` in modalità TAP). macOS da fare.
   - **Con-ponte**: fatto su Linux con una `macvtap` in bridge sulla scheda fisica (come libvirt:
     lascia intatti IP e rotte dell'host, reversibile). Su Windows non c'è (servirebbe un driver di
     filtro pacchetti non ridistribuibile o da firmare noi), quindi lì si usa NAT o solo-host.
     macOS (`feth`) da fare.
- virtio: più code per dispositivo
- ✅ Guest Additions: Windows 7, 8 e 8.1. Usano i driver virtio-win **0.1.173** (l'ultima build con
  catalogo firmato **SHA-1**, che questi sistemi validano da soli: la 0.1.190+ è SHA-256 e senza
  l'update KB4474419 Windows 7 mostra il rosso "impossibile verificare l'autore"). Il Setup pre-carica
  il certificato Red Hat in TrustedPublisher, così i driver si installano **senza alcun prompt né
  modalità test**; aggiunge gli INF con la vecchia sintassi `pnputil -i -a` (`/add-driver` è solo da
  Windows 8). Provato su Windows 7 Starter SP1 32-bit e Ultimate RTM 64-bit: install silenzioso e boot
  da disco virtio confermati. 8/8.1 seguono lo stesso identico meccanismo (vendorizzati, non ancora
  avviati su un guest reale). Niente viogpudo/viofs lì (esistono solo per Windows 10/11)
- ✅ Disco virtio in un Windows già installato su IDE/SATA: il Setup delle Guest Additions pre-carica
  viostor (servizio boot-start + Critical Device Database per gli ID PCI virtio-blk), così dopo il
  passaggio del controller a virtio-blk Windows continua a bootare (da provare in un guest reale)
- Salvataggio dello stato: comprimere la RAM (2 GB richiedono minuti su un disco USB)
- Pause dei processori virtuali con l'host carico: Linux a volte segnala "vblank wait timed out"
  e letture lente dell'orologio (capire quanto il blocco unico dei dispositivi trattiene le vCPU)
- ✅ Batteria e alimentatore ACPI nel guest quando l'host è un portatile: carica, stato e, quando
  l'host riporta il flusso, tempo residuo (present rate reale in `_BST`; "sconosciuto" se l'host non
  lo sa, senza inventarlo). Letto su Windows (`GetSystemPowerStatus`) e Linux (`/sys/class/power_supply`)
- HPET: non necessario oggi. Windows 11 24H2 accetta come orologio l'HPET o il timer dell'APIC, e
  CardBox fornisce già quest'ultimo; non è un requisito confermato del 24H2. Lo costruiremo (device
  MMIO a 0xFED00000 + routing legacy via IOAPIC + tabella ACPI HPET) solo se un 24H2 reale mostra un
  problema di orologio
- SMM e chipset Q35: protezione completa di Secure Boot e versioni più nuove di edk2
- 🔧 Installer grafico multipiattaforma in Rust e Slint, senza runtime da installare a parte:
  - ✅ Windows: installer `.exe` per-utente (Slint, senza amministratore) + `.msi` per-macchina (WiX)
  - ✅ Linux: pacchetti `.deb`, `.rpm` e `.AppImage` autonomo (nfpm + linuxdeploy)
  - ⏳ macOS: da fare (Fase 5)
  - Guest Additions incluse nei binari; artefatti pubblicati come release su GitHub (v0.1.0)

## Fase 5: altri host ⏳
- macOS Intel: backend Hypervisor.framework, GUI e installer, dopo tutto il resto (prove su un MacBook Pro del 2012)
- Interprete: i386 completo (protected mode, paginazione), poi x86-64, per
  Apple Silicon e host a 32 bit senza virtualizzazione hardware
