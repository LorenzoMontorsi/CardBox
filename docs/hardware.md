# Hardware emulato

[← CardBox](../README.md)

Un PC standard (i440FX/PIIX3, APIC, ACPI, VGA, USB), pensato per qualsiasi sistema operativo.

- CPU x86, **fino a 64 vCPU (SMP)** con WHP/KVM (1 con l'interprete): real mode, protected mode a 32 bit e long mode a 64 bit con WHP/KVM
- Firmware a scelta per macchina: **BIOS** (SeaBIOS + SeaVGABIOS), **UEFI** a 64 o a 32 bit (OVMF,
  con le variabili in una flash CFI salvata in `nvram.fd` nella cartella della VM; richiede WHP/KVM
  e almeno 128 MB di RAM), oppure avvio diretto del settore di boot
- **Audio** Intel HD Audio, con uscita e (se consentito) microfono dell'host
- **Secure Boot** a scelta (UEFI), con le chiavi Microsoft che firmano Windows e le distribuzioni
  Linux. Verifica la catena di avvio, ma senza SMM non resiste a un guest già compromesso: il suo
  kernel potrebbe modificare la flash delle variabili
- **TPM 2.0** a scelta (BIOS o UEFI): interfaccia CRB, chiavi RSA ed ECC, PCR SHA-1 e SHA-256, NV,
  policy e attestazione. Le chiavi stanno, non cifrate, in `tpm.bin` nella cartella della VM
- Chipset i440FX/PIIX3 sul bus PCI (routing PIRQ e `_PRT` ACPI), PIC 8259 master/slave, PIT 8254, CMOS/RTC, porte 0x61/0x92
- Controller PS/2 i8042: tastiera e mouse (protocollo IntelliMouse con rotellina)
- Local APIC (emulato da WHP/KVM) e IOAPIC; ACPI con tabelle generate, PM timer, pulsante di accensione e spegnimento S5;
  tabelle SMBIOS (marca, modello, UUID, processori, memoria)
- Scheda video **VGA standard Bochs/QEMU** (PCI 1234:1111): modo testo, VGA planare a 16 colori
  (12h e simili), 256 colori (13h e "mode X") e modi **VBE** fino a 32 bpp con framebuffer lineare da 16 MiB sul BAR0 (driver `bochs-drm` su Linux,
  VESA per gli altri sistemi), mostrata nella finestra `cardbox-vm`, che ridimensiona l'immagine
  senza sgranarla e va a schermo intero (Ctrl destro + F)
- **virtio-gpu** nella stessa scheda (predefinita nelle macchine nuove): la risoluzione del sistema
  ospite segue la finestra, un pixel per un pixel. In Linux il driver c'è già, in Windows 10 e 11
  arriva dalle Guest Additions; senza driver resta una VGA standard
- **Barra dei comandi** in alto al centro della finestra: tasti speciali (Ctrl+Alt+Canc, Alt+Tab...),
  snapshot, schermo intero, arresto e salvataggio. A schermo intero si nasconde e ricompare
  tenendo il puntatore sul bordo superiore
- **Risoluzione del monitor** a scelta per macchina, fino a 3840×2160 (EDID): con quella del proprio
  schermo l'immagine resta nitida anche a schermo intero. La seguono il firmware UEFI, e con lui i
  sistemi che ne usano lo schermo, e Linux; con il BIOS gli altri sistemi la scelgono dalle loro impostazioni
- **Guest Additions**: un CD con i driver virtio firmati da Microsoft, l'agente per gli appunti e
  le cartelle condivise, da inserire dal menu del disco con la macchina accesa. Un programma con
  finestra installa tutto da solo: `Setup.exe` in Windows 10 e 11, `Setup-Linux` in Linux a 64 bit
  (altrove `linux/installa.sh`)
- **Cartelle condivise** (virtio-fs): le cartelle del computer scelte per ogni macchina, anche in
  sola lettura. In Windows sono nell'unità Z:, in Linux in `/media/cardbox`. La macchina non può
  uscirne: i collegamenti simbolici non vengono seguiti. In Windows usano
  [WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp)
- **Appunti condivisi** (testo), spenti finché non li attivi: solo verso il guest, solo verso il
  computer o in entrambe le direzioni
- **USB UHCI** (PIIX3) con un **tablet USB HID**: il puntatore dell'host si muove nel guest senza
  doverlo catturare; in assenza di driver USB si usa il mouse PS/2
- Fino a 4 schede di rete **Intel PRO/1000 MT (82540EM, e1000)** con offload dei checksum e TSO,
  oppure paravirtualizzate **virtio-net** (virtio 1.0 con MSI-X e interfaccia legacy, driver inclusi in Linux),
  collegate a una **NAT in modalità utente** come quella di VirtualBox: rete 10.0.2.0/24 con DHCP,
  DNS (risolto dall'host), TCP/UDP e **ping** verso Internet (senza privilegi di amministratore) e **inoltro delle porte**
  (in ascolto su 127.0.0.1 dell'host); il gateway 10.0.2.2 è l'host stesso. In alternativa:
  **rete interna** con nome (macchine fra loro, come la "Rete interna" di VirtualBox); **rete NAT**
  con nome (macchine fra loro *e* Internet, un indirizzo distinto a testa via DHCP, ognuna con la sua
  NAT); **solo host** (macchine fra loro e con l'host, isolate da Internet); **con ponte** (la macchina
  sulla LAN fisica, indirizzo dal router — solo Linux/macOS). Interna e NAT-network girano in modalità
  utente senza driver; solo-host (tutte le piattaforme) e con-ponte (Linux/macOS) usano sull'host una
  scheda di rete virtuale TAP — su Windows il driver firmato `tap-windows6` di OpenVPN, installato
  all'occorrenza (serve l'amministratore una volta), dà il solo-host. Il con-ponte su Windows non è
  disponibile (servirebbe un driver di filtro pacchetti non ridistribuibile): lì si usa NAT o solo-host
- Controller dei dischi a scelta per macchina: **IDE PIIX3** con DMA bus-master (dischi sul canale
  primario, **CD-ROM ATAPI** sul secondario, boot El Torito) oppure **SATA AHCI** (Intel ICH9: LBA48,
  NCQ a 32 comandi, CD ATAPI, boot dal BIOS) oppure dischi paravirtualizzati **virtio-blk**
- UART 16550A su COM1 (`0x3F8`, IRQ 4), fw_cfg (`0x510`), debugcon (`0x402`), porta di uscita debug (`0xF4`)

## Dischi virtuali

- **raw** (`.img`): immagine piatta
- **CBD** (`.cbd`, CardBox Disk): allocazione dinamica a blocchi da 1 MiB, simile a VDI;
  occupa spazio solo per i blocchi scritti. `cardbox disk convert` converte tra i due formati.

  Le immagini **differenziali** registrano solo le modifiche rispetto a un'altra immagine:
  uno snapshot congela il disco e la macchina prosegue su un nuovo file differenziale (senza
  copiare nulla); eliminandolo i file vengono riuniti.
