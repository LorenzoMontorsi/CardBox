# Riga di comando

[← CardBox](../README.md)

```sh
cardbox hostinfo                 # backend disponibili su questo computer
cardbox demo                     # crea la VM "Demo" con un disco avviabile di prova
cardbox start Demo               # avvia; scrivi nel terminale, Esc spegne il guest
cardbox-gui                      # CardBox Manager
cardbox-vm Demo                  # avvia una VM nella sua finestra (schermo e tastiera)
```

## Avviare una ISO

Per esempio Linux Mint:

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

## Tutto il resto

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
cardbox nic Ubuntu --adapter 2 --natnet lab       # come la NAT, ma le macchine si vedono + Internet
cardbox nic Ubuntu --adapter 2 --hostonly lab     # macchine + host, isolate da Internet
cardbox nic Ubuntu --adapter 2 --bridged casa     # direttamente sulla LAN fisica (Windows: scheda TAP)
cardbox nic Ubuntu --adapter 3 --attach off      # nat|natnetwork|hostonly|bridged|internal|none|off; --mac random
cardbox cdrom Ubuntu --eject
cardbox cdrom Windows --additions                 # driver virtio e agente per gli appunti
cardbox modify Ubuntu --clipboard both            # off | to-guest | to-host | both
cardbox modify Ubuntu --share foto=~/Foto         # cartella condivisa; con ",ro" in sola lettura
cardbox modify Ubuntu --unshare foto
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
