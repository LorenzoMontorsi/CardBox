# CardBox

CardBox è un gestore di macchine virtuali multipiattaforma scritto in Rust,
ispirato a VirtualBox. Gira su **Windows**, **Linux** e **macOS**.

| Sistema host | Esecuzione della VM |
|--------------|---------------------|
| Windows x86_64 | **WHP** (Windows Hypervisor Platform), accelerazione hardware |
| Linux x86_64 | **KVM**, accelerazione hardware |
| macOS (Intel e Apple Silicon) | interprete x86 software |
| tutti | interprete x86 software (fallback automatico) |

> Hypervisor.framework sui Mac Apple Silicon esegue solo codice ARM, quindi
> per guest x86 su macOS si usa l'interprete. Un backend HVF per i Mac Intel
> è tra i prossimi passi.

## Struttura

```
crates/
  cardbox-core   registro VM, configurazione TOML, snapshot, clone, dischi virtuali
  cardbox-vmm    hypervisor: RAM guest, bus I/O, dispositivi, backend WHP/KVM/interprete
  cardbox-tpm    TPM 2.0 software, in Rust puro
  cardbox-cli    comando `cardbox` (equivalente di VBoxManage)
  cardbox-gui    CardBox Manager (cardbox-gui) e finestra della VM (cardbox-vm), in Slint
  cardbox-additions  contenuto e scrittura del CD Guest Additions
guest-additions/ driver e agente per il sistema ospite (di terzi, vedi il suo README)
firmware/        SeaBIOS, SeaVGABIOS (LGPL-3.0) e OVMF (BSD), incorporati nell'eseguibile
```

### Hardware emulato

Un PC ISA classico, sufficiente per SeaBIOS e per avviare una ISO:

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
- **Guest Additions**: un CD con i driver virtio firmati da Microsoft e l'agente per gli appunti,
  da inserire dal menu del disco con la macchina accesa. In Windows 10 e 11 si avvia `Installa.cmd`;
  in Linux basta il pacchetto `spice-vdagent` (o `linux/installa.sh`)
- **Appunti condivisi** (testo), spenti finché non li attivi: solo verso il guest, solo verso il
  computer o in entrambe le direzioni
- **USB UHCI** (PIIX3) con un **tablet USB HID**: il puntatore dell'host si muove nel guest senza
  doverlo catturare; in assenza di driver USB si usa il mouse PS/2
- Fino a 4 schede di rete **Intel PRO/1000 MT (82540EM, e1000)** con offload dei checksum e TSO,
  oppure paravirtualizzate **virtio-net** (virtio 1.0 con MSI-X e interfaccia legacy, driver inclusi in Linux),
  collegate a una **NAT in modalità utente** come quella di VirtualBox: rete 10.0.2.0/24 con DHCP,
  DNS (risolto dall'host), TCP/UDP e **ping** verso Internet (senza privilegi di amministratore) e **inoltro delle porte**
  (in ascolto su 127.0.0.1 dell'host); il gateway 10.0.2.2 è l'host stesso. In alternativa una
  **rete interna** con nome, che collega tra loro le macchine come la "Rete interna" di VirtualBox
- Controller dei dischi a scelta per macchina: **IDE PIIX3** con DMA bus-master (dischi sul canale
  primario, **CD-ROM ATAPI** sul secondario, boot El Torito) oppure **SATA AHCI** (Intel ICH9: LBA48,
  NCQ a 32 comandi, CD ATAPI, boot dal BIOS) oppure dischi paravirtualizzati **virtio-blk**
- UART 16550A su COM1 (`0x3F8`, IRQ 4), fw_cfg (`0x510`), debugcon (`0x402`), porta di uscita debug (`0xF4`)

### Dischi virtuali

- **raw** (`.img`): immagine piatta
- **CBD** (`.cbd`, CardBox Disk): allocazione dinamica a blocchi da 1 MiB, simile a VDI;
  occupa spazio solo per i blocchi scritti. `cardbox disk convert` converte tra i due formati.

  Le immagini **differenziali** registrano solo le modifiche rispetto a un'altra immagine:
  uno snapshot congela il disco e la macchina prosegue su un nuovo file differenziale (senza
  copiare nulla); eliminandolo i file vengono riuniti.

## Compilazione

```sh
cargo build --release            # compila tutto
cargo test --workspace           # test (quelli hardware vengono saltati se WHP/KVM manca)
```

Linux: per la GUI servono `libfontconfig1-dev libxkbcommon-dev libwayland-dev libasound2-dev`.
Per KVM l'utente deve poter accedere a `/dev/kvm` (gruppo `kvm`).

Windows: per l'accelerazione attiva la funzionalità facoltativa
"Piattaforma hypervisor Windows". Senza di essa CardBox usa l'interprete.

## Uso rapido

```sh
cardbox hostinfo                 # backend disponibili su questo computer
cardbox demo                     # crea la VM "Demo" con un disco avviabile di prova
cardbox start Demo               # avvia; scrivi nel terminale, Esc spegne il guest
cardbox-gui                      # CardBox Manager
cardbox-vm Demo                  # avvia una VM nella sua finestra (schermo e tastiera)
```

Avviare una ISO (per esempio Linux Mint):

```sh
cardbox create Mint --memory 2048 --os Linux
cardbox cdrom Mint ~/Downloads/linuxmint-27-cinnamon-64bit.iso
cardbox-vm Mint                                  # finestra con lo schermo del guest
cardbox start Mint --timeout 20 --screen         # oppure da terminale: stampa lo schermo alla fine
cardbox start Mint --firmware-log bios.log       # log di debug di SeaBIOS
# avvio di Linux con la console sulla seriale (scrive nel guest dopo 3 secondi):
cardbox start Mint --type "3:{tab}{bs}{bs}{bs}{bs}{bs}{bs}{bs}{bs}{bs}{bs}{bs}{bs}{bs}{bs}{bs}{bs} console=ttyS0{enter}"
cardbox start Mint --power-button 120             # spegnimento ACPI pulito dopo 2 minuti
```

Altri comandi:

```sh
cardbox create Ubuntu --memory 2048 --cpus 2 --disk-size 20480
cardbox list --long
cardbox info Ubuntu
cardbox modify Ubuntu --memory 4096 --accel interp --serial file:com1.log
cardbox modify Ubuntu --firmware uefi            # auto (BIOS) | bios | uefi | uefi32 | direct
cardbox modify Ubuntu --secure-boot on --tpm on
cardbox modify Ubuntu --vram 32 --resolution 3840x2160  # o auto (1280x800)
cardbox modify Ubuntu --usb-tablet off --boot disk,cdrom
cardbox modify Ubuntu --audio on --microphone off  # scheda audio Intel HD Audio
cardbox modify Ubuntu --clock local               # auto (ora locale per Windows) | utc | local
cardbox modify Ubuntu --storage sata              # ide | sata (AHCI) | virtio
cardbox nic Ubuntu --adapter 1 --model virtio     # e1000 | virtio
cardbox nic Ubuntu --adapter 1 --attach nat --forward tcp:2222:22
cardbox nic Ubuntu --adapter 2 --intnet lab       # rete interna 'lab' tra macchine
cardbox nic Ubuntu --adapter 3 --attach off      # nat | internal | none | off; --mac random
cardbox cdrom Ubuntu --eject
cardbox cdrom Windows --additions                 # driver virtio e agente per gli appunti
cardbox modify Ubuntu --clipboard both            # off | to-guest | to-host | both
cardbox attach Ubuntu ./altro.cbd --slot 1      # 0, 1 o 3 (il 2 è il CD/DVD)
cardbox snapshot Ubuntu take pulito               # immediato: usa dischi differenziali
cardbox snapshot Ubuntu restore pulito
cardbox start Ubuntu --save-after 120             # salva lo stato: il prossimo start riprende da lì
cardbox start Ubuntu --snapshot-after 60:acceso   # snapshot della macchina accesa
cardbox discard Ubuntu                            # scarta lo stato salvato
cardbox clone Ubuntu Ubuntu-2
cardbox start Ubuntu --timeout 60 --regs
cardbox disk create disco.cbd --size 8192
cardbox disk convert disco.cbd disco.img --format raw
cardbox delete Ubuntu-2
```

Le macchine si trovano in `~/CardBox VMs`; per cambiare cartella usa `--home` o `CARDBOX_HOME`.

## Architettura

Come VirtualBox, ogni VM gira **in un processo separato**: la GUI avvia
`cardbox-vm <vm>` (la finestra della macchina, come VirtualBoxVM) e ne collega
stdin/stdout, cioè la porta seriale COM1, alla scheda Console. In questo modo
un crash della VM non chiude il manager. Inoltre WHP consente una sola
partizione attiva per processo.
Un lock sul file (`.running.lock`) indica che una VM è in esecuzione; se il
processo termina, il sistema operativo lo rilascia da solo.

Con l'accelerazione hardware la macchina parte come un PC vero, da SeaBIOS o da OVMF
(UEFI: premi Esc sul logo TianoCore per le impostazioni del firmware).
L'interprete (usato sugli host a 32 bit e dove manca WHP/KVM) esegue per ora
solo codice 8086/186, quindi avvia direttamente il settore di boot.

Su host a 32 bit (`i686-pc-windows-msvc`, `i686-unknown-linux-gnu`) CardBox
compila e funziona con l'interprete: WHP e KVM esistono solo a 64 bit.

## Stato e prossimi passi

Le fasi 1 e 2 della [scaletta](ROADMAP.md) sono complete, la fase 3 è a
buon punto e la fase 4 è a buon punto (impostazioni per macchina, rete NAT e interna, SMP,
SATA, virtio, UEFI, Secure Boot, TPM, salvataggio dello stato e snapshot a caldo): CardBox emula un PC standard (i440FX/PIIX3, APIC, ACPI, VGA
Bochs/QEMU, USB), quindi è pensato per qualsiasi sistema guest. La ISO live
di Linux Mint 27 (usata come test) arriva al desktop Cinnamon nella finestra
della VM, usabile con mouse e tastiera, su Windows (WHP) e su Linux (KVM), e
naviga in Internet attraverso la NAT e si spegne in modo pulito (pulsante
"Arresta" della finestra). Con "Salva stato" la macchina si ferma e riprende
dopo, al punto esatto in cui era; "Snapshot" fotografa la macchina accesa.
Anche Windows 10 a 32 bit (BIOS) e Windows 11 (UEFI, Secure Boot e TPM 2.0) si
installano da zero e funzionano, con i soli driver già presenti in Windows.
Prossimo passo: cartelle condivise.

I controlli della CI si eseguono in locale con `scripts/check.sh` (la CI su
GitHub parte solo a mano).

## Licenza

CardBox è distribuito con doppia licenza, a scelta:
[MIT](LICENSE-MIT) oppure [Apache 2.0](LICENSE-APACHE).

Il firmware nella cartella `firmware/` è di terzi: SeaBIOS e SeaVGABIOS hanno licenza
LGPL-3.0, OVMF (edk2) BSD-2-Clause-Patent. Vedi [firmware/README.md](firmware/README.md).

Anche il contenuto del CD per il sistema ospite è di terzi: driver virtio-win (BSD-3-Clause) e
agente SPICE per Windows (GPL-2.0-or-later). Vedi [guest-additions/README.md](guest-additions/README.md).
