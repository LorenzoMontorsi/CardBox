<div align="center">

<img src="docs/img/logo.svg" width="110" alt="">

# CardBox

**Macchine virtuali semplici, scritte in Rust.**<br>
Windows, Linux e altri sistemi in una finestra del tuo computer.

[Per iniziare](#per-iniziare) · [Funzioni](#funzioni) · [Comandi](docs/comandi.md) · [Hardware](docs/hardware.md) · [Architettura](docs/architettura.md) · [Scaletta](ROADMAP.md)

<img src="docs/img/windows11.jpg" width="820" alt="Windows 11 in una finestra di CardBox">

</div>

## Funzioni

<table>
<tr>
<td width="33%" valign="top"><h3>⚡ Veloce</h3>Accelerazione hardware con WHP su Windows e KVM su Linux, fino a 64 processori.</td>
<td width="33%" valign="top"><h3>🔒 Pronto per Windows 11</h3>UEFI, Secure Boot e TPM 2.0. Si installa senza trucchi.</td>
<td width="33%" valign="top"><h3>🖥️ Schermo nitido</h3>La risoluzione segue la finestra, un pixel per un pixel.</td>
</tr>
<tr>
<td valign="top"><h3>📁 Cartelle condivise</h3>Le cartelle che scegli, anche in sola lettura. Il resto del computer resta fuori.</td>
<td valign="top"><h3>📸 Snapshot</h3>Anche a macchina accesa, senza copiare i dischi. Salvi lo stato e riprendi da lì.</td>
<td valign="top"><h3>🌐 Rete</h3>NAT con inoltro delle porte e reti interne, senza permessi di amministratore.</td>
</tr>
<tr>
<td valign="top"><h3>📋 Appunti</h3>Copia e incolla del testo, nelle direzioni che decidi tu.</td>
<td valign="top"><h3>🔊 Audio</h3>Uscita e, se lo permetti, microfono.</td>
<td valign="top"><h3>💿 Guest Additions</h3>Un solo Setup installa tutto. Driver firmati, niente modalità test.</td>
</tr>
</table>

<table>
<tr>
<td width="50%"><img src="docs/img/manager.png" alt="CardBox Manager: le impostazioni di una macchina"></td>
<td width="50%"><img src="docs/img/linux-mint.jpg" alt="Linux Mint con le cartelle condivise"></td>
</tr>
<tr>
<td align="center"><sub>Ogni macchina ha le sue impostazioni</sub></td>
<td align="center"><sub>Linux Mint con le cartelle condivise</sub></td>
</tr>
</table>

## Per iniziare

```sh
git clone https://github.com/LorenzoMontorsi/CardBox.git
cd CardBox
cargo build --release
./target/release/cardbox-gui
```

1. **Crea** una macchina e scegli memoria e disco.
2. **Inserisci** la ISO del sistema in *Archiviazione*.
3. **Avvia**. A sistema installato, dal menu 💿 della finestra inserisci le Guest Additions.

<details>
<summary><b>Che cosa serve per compilare</b></summary>

| | |
|---|---|
| **Windows** | Rust. Per la velocità piena attiva la funzionalità "Piattaforma hypervisor Windows" |
| **Linux** | Rust e `libfontconfig1-dev libxkbcommon-dev libwayland-dev libasound2-dev`. L'utente deve stare nel gruppo `kvm` |

</details>

<details>
<summary><b>Dove sono i file della macchina</b></summary>

In `~/CardBox VMs`. Per cambiare cartella usa `--home` o la variabile `CARDBOX_HOME`.

</details>

<details>
<summary><b>Dove trovo le cartelle condivise</b></summary>

Dopo il Setup delle Guest Additions, in Windows nell'unità `Z:`, in Linux in `/media/cardbox`.

</details>

## Dove funziona

| Computer | Esecuzione | Stato |
|---|---|:---:|
| Windows a 64 bit | WHP | ✅ |
| Linux a 64 bit | KVM | ✅ |
| macOS | interprete | 🚧 |
| Sistemi a 32 bit | interprete | 🚧 |

L'interprete per ora esegue solo codice a 16 bit: non avvia i sistemi moderni.

**Provati come sistemi ospiti:** Windows 11, Windows 10 a 32 bit, Linux Mint 27.

## Sicurezza

CardBox è software libero: il codice è tutto qui, chiunque può leggerlo e ricompilarlo. I programmi delle Guest Additions non sono firmati — una firma richiede un certificato a pagamento — ma si presentano con nome, icona e metadati onesti, e sono verificabili su VirusTotal.

<a href="https://www.virustotal.com/gui/file/14d658b859a1c69de68d73142d89c419c0ba219fe0f009a5abb3d86236757d7d">
  <img src="docs/img/virustotal.png" alt="Setup.exe su VirusTotal: 0/70" width="760">
</a>

- **Setup.exe** → [**0/70** su VirusTotal](https://www.virustotal.com/gui/file/14d658b859a1c69de68d73142d89c419c0ba219fe0f009a5abb3d86236757d7d): nessun antivirus lo segnala.
- **Setup-Linux** → [1/65 su VirusTotal](https://www.virustotal.com/gui/file/67d4a7c86984e7e9a7b9ac5b9a6607e7acd28a7077d9aa9e54767837467fdcc9): l'unico a segnalarlo è Microsoft Defender, con un rilevamento automatico (`Wacatac.B!ml`), notoriamente fra i falsi positivi più frequenti. È per di più il motore di *Windows* applicato a un binario *Linux* (che su Windows non girerebbe mai): ClamAV e tutti gli altri lo danno pulito.

I link mostrano sempre il risultato aggiornato. Per controllare di avere i file originali:

```
Setup.exe    14d658b859a1c69de68d73142d89c419c0ba219fe0f009a5abb3d86236757d7d
Setup-Linux  67d4a7c86984e7e9a7b9ac5b9a6607e7acd28a7077d9aa9e54767837467fdcc9
```

## Licenza

[MIT](LICENSE-MIT) oppure [Apache 2.0](LICENSE-APACHE), a scelta.

<details>
<summary><b>Componenti di terzi</b></summary>

| Componente | Licenza |
|---|---|
| SeaBIOS, SeaVGABIOS | LGPL-3.0 |
| OVMF (edk2) | BSD-2-Clause-Patent |
| Driver virtio-win | BSD-3-Clause |
| Agente SPICE per Windows | GPL-2.0-or-later |
| [WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp) | GPL-3.0 con eccezione per il software libero |

Dettagli in [firmware](firmware/README.md) e [guest-additions](guest-additions/README.md).

</details>
