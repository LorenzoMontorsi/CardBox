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
  cardbox-cli    comando `cardbox` (equivalente di VBoxManage)
  cardbox-gui    CardBox Manager, interfaccia grafica in Slint
```

### Hardware emulato

- CPU x86 (1 vCPU), avvio in real mode dal settore di boot del disco nello slot 0
- UART 16550 su COM1 (`0x3F8`): console seriale in ingresso e in uscita
- Controller ATA/IDE PIO (`0x1F0`–`0x1F7`, `0x3F6`): LBA28/CHS, IDENTIFY, letture e scritture multisettore
- Porta di uscita debug (`0xF4`): il guest può spegnere la VM restituendo un codice

### Dischi virtuali

- **raw** (`.img`): immagine piatta
- **CBD** (`.cbd`, CardBox Disk): allocazione dinamica a blocchi da 1 MiB, simile a VDI;
  occupa spazio solo per i blocchi scritti. `cardbox disk convert` converte tra i due formati.

## Compilazione

```sh
cargo build --release            # compila tutto
cargo test --workspace           # test (quelli hardware vengono saltati se WHP/KVM manca)
```

Linux: per la GUI servono `libfontconfig1-dev libxkbcommon-dev libwayland-dev`.
Per KVM l'utente deve poter accedere a `/dev/kvm` (gruppo `kvm`).

Windows: per l'accelerazione attiva la funzionalità facoltativa
"Piattaforma hypervisor Windows". Senza di essa CardBox usa l'interprete.

## Uso rapido

```sh
cardbox hostinfo                 # backend disponibili su questo computer
cardbox demo                     # crea la VM "Demo" con un disco avviabile di prova
cardbox start Demo               # avvia; scrivi nel terminale, Esc spegne il guest
cardbox-gui                      # CardBox Manager
```

Altri comandi:

```sh
cardbox create Ubuntu --memory 2048 --cpus 2 --disk-size 20480
cardbox list --long
cardbox info Ubuntu
cardbox modify Ubuntu --memory 4096 --accel interp --serial file:com1.log
cardbox attach Ubuntu ./altro.cbd --slot 1
cardbox snapshot Ubuntu take pulito
cardbox snapshot Ubuntu restore pulito
cardbox clone Ubuntu Ubuntu-2
cardbox start Ubuntu --timeout 60 --regs
cardbox disk create disco.cbd --size 8192
cardbox disk convert disco.cbd disco.img --format raw
cardbox delete Ubuntu-2
```

Le macchine si trovano in `~/CardBox VMs`; per cambiare cartella usa `--home` o `CARDBOX_HOME`.

## Architettura

Come VirtualBox, ogni VM gira **in un processo separato**: la GUI avvia
`cardbox start <vm>` e ne collega stdin/stdout alla scheda Console. In questo
modo un crash della VM non chiude il manager. Inoltre WHP consente una sola
partizione attiva per processo.
Un lock sul file (`.running.lock`) indica che una VM è in esecuzione; se il
processo termina, il sistema operativo lo rilascia da solo.

## Stato e prossimi passi

Questa prima versione avvia settori di boot in real mode (vedi il disco demo).
Per avviare sistemi operativi completi, come una ISO di Linux Mint, servono:

1. firmware BIOS (SeaBIOS) o UEFI caricato nella ROM del guest
2. PIC/PIT, poi APIC/IOAPIC, e consegna degli interrupt
3. lettore CD-ROM ATAPI per le ISO
4. scheda video VGA/framebuffer, tastiera PS/2 e finestra di visualizzazione nella GUI
5. MMIO, protected mode e long mode nei backend hardware
6. più vCPU, rete virtuale, backend Hypervisor.framework per i Mac Intel
