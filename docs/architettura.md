# Architettura

[← CardBox](../README.md)

```
crates/
  cardbox-core   registro VM, configurazione TOML, snapshot, clone, dischi virtuali
  cardbox-vmm    hypervisor: RAM guest, bus I/O, dispositivi, backend WHP/KVM/interprete
  cardbox-tpm    TPM 2.0 software, in Rust puro
  cardbox-cli    comando `cardbox` (equivalente di VBoxManage)
  cardbox-gui    CardBox Manager (cardbox-gui) e finestra della VM (cardbox-vm), in Slint
  cardbox-additions  contenuto e scrittura del CD Guest Additions
  cardbox-additions-setup  Setup grafico delle Guest Additions (Windows e Linux)
guest-additions/ driver e agente per il sistema ospite (di terzi, vedi il suo README)
firmware/        SeaBIOS, SeaVGABIOS (LGPL-3.0) e OVMF (BSD), incorporati nell'eseguibile
```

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

## Sviluppo

```sh
cargo test --workspace           # quelli hardware vengono saltati se WHP/KVM manca
scripts/check.sh                 # tutti i controlli, in locale (la CI su GitHub parte solo a mano)
```
