# Guest Additions

Contenuto del CD che CardBox crea e inserisce dal menu del disco nella finestra
della macchina (o con `cardbox cdrom <vm> --additions`). I file sono incorporati nei
programmi dal crate `cardbox-additions`, che scrive anche l'immagine ISO.

| Cartella | Progetto | Licenza |
|----------|----------|---------|
| `windows/w1*` | [virtio-win](https://github.com/virtio-win/kvm-guest-drivers-windows) 0.1.302: NetKVM, viostor, vioserial, viogpudo, viofs | BSD-3-Clause |
| `windows/spice-vdagent-x64-*.msi` | [vd_agent, fork nefarius](https://github.com/nefarius/vd_agent) 0.13.0 (appunti e file trascinati), firmato da Nefarius Software Solutions e.U. | GPL-2.0-or-later |
| `windows/w7-*`, `windows/w8*` | virtio-win 0.1.173: NetKVM, viostor, vioserial | BSD-3-Clause |
| `windows/before-10/spice-vdagent-x64-*.msi` | come la riga sotto, a 64 bit, per Windows 7, 8 e 8.1: quello nuovo vuole la Universal CRT | GPL-2.0-or-later |
| `windows/spice-vdagent-x86-*.msi` | [spice-vdagent per Windows](https://www.spice-space.org/) 0.10.0 (solo appunti) | GPL-2.0-or-later |
| `windows/winfsp-*.msi` | [WinFsp - Windows File System Proxy](https://github.com/winfsp/winfsp) 2.2, Copyright (C) Bill Zissimopoulos | GPL-3.0 con eccezione per il software libero |
| `Installa.cmd` | CardBox, per Windows 7, 8 e 8.1: `Setup.exe` è in Rust e su Windows 7 non parte | come CardBox |
| `Setup.exe`, `Setup-Linux` | CardBox, crate `cardbox-additions-setup` | come CardBox |

I driver vengono dalla ISO stabile di virtio-win, non modificati: i cataloghi sono firmati da
Microsoft ("Windows Hardware Compatibility Publisher"), quindi si installano con Secure Boot
attivo e senza modalità test. I sorgenti dell'agente sono nel CD, come chiede la GPL
(`licenze/vdagent-win-0.13.0.tar.xz` per il 64 bit, con i sottomoduli spice-common e
spice-protocol; `licenze/vdagent-win-0.10.0.tar.xz` per il 32 bit). L'agente è un programma a
parte: CardBox gli parla solo attraverso la porta seriale virtio, con il protocollo pubblico di
SPICE.

WinFsp è l'installer originale, non modificato e firmato dal suo autore.

I due Setup si rigenerano con `scripts/build-additions-setup.sh`: in Windows quello per Windows
(32 bit, senza runtime C esterno), in Linux quello per Linux (x86-64, glibc 2.28 o successiva,
con `cargo-zigbuild`).

SHA-256 dei pacchetti:

```
36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19  winfsp-2.2.26323.msi
01ece947b86b83c7f777ef9548b4bc61cfd783d0bd2ed99160cdee77686b62de  spice-vdagent-x64-0.13.0.msi
db2779e2f746c1c7bb45d90203dde1691269a57b99bdf39afbe4aa391e04fced  spice-vdagent-x86-0.10.0.msi
77629435705bc27dd7d2525e9d2084f72dbab5fdbf310e812f91332fe18d00eb  before-10/spice-vdagent-x64-0.10.0.msi
ffea1c8254fa06d3ebb12059586b41feccb17f11ba787398f875baa1fba47fc3  vdagent-win-0.13.0.tar.xz
918be9638164212d1787f9a9107584c5445adc638e592ae9260ec0797b25020d  vdagent-win-0.10.0.tar.xz
```
