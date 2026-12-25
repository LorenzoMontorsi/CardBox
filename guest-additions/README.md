# Guest Additions

Contenuto del CD che CardBox crea e inserisce dal menu del disco nella finestra
della macchina (o con `cardbox cdrom <vm> --additions`). I file sono incorporati nei
programmi dal crate `cardbox-additions`, che scrive anche l'immagine ISO.

| Cartella | Progetto | Licenza |
|----------|----------|---------|
| `windows/w1*` | [virtio-win](https://github.com/virtio-win/kvm-guest-drivers-windows) 0.1.302: NetKVM, viostor, vioserial, viogpudo | BSD-3-Clause |
| `windows/spice-vdagent-*.msi` | [spice-vdagent per Windows](https://www.spice-space.org/) 0.10.0 | GPL-2.0-or-later |

I driver vengono dalla ISO stabile di virtio-win, non modificati: i cataloghi sono firmati da
Microsoft ("Windows Hardware Compatibility Publisher"), quindi si installano con Secure Boot
attivo e senza modalità test. I sorgenti dell'agente sono nel CD, come chiede la GPL
(`licenze/vdagent-win-0.10.0.tar.xz`). L'agente è un programma a parte: CardBox gli parla solo
attraverso la porta seriale virtio, con il protocollo pubblico di SPICE.

SHA-256 dei pacchetti di spice-space.org:

```
77629435705bc27dd7d2525e9d2084f72dbab5fdbf310e812f91332fe18d00eb  spice-vdagent-x64-0.10.0.msi
db2779e2f746c1c7bb45d90203dde1691269a57b99bdf39afbe4aa391e04fced  spice-vdagent-x86-0.10.0.msi
918be9638164212d1787f9a9107584c5445adc638e592ae9260ec0797b25020d  vdagent-win-0.10.0.tar.xz
```
