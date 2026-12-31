<div align="center">

<img src="docs/img/logo.svg" width="110" alt="">

# CardBox

**Simple virtual machines, written in Rust.**<br>
Windows, Linux and other systems in a window on your computer.

<sub><a href="#-download--scarica">Download</a> · <a href="#english">English</a> · <a href="#italiano">Italiano</a> · <a href="docs/comandi.md">Commands</a> · <a href="docs/hardware.md">Hardware</a> · <a href="docs/architettura.md">Architecture</a> · <a href="ROADMAP.md">Roadmap</a></sub>

<img src="docs/img/windows11.jpg" width="820" alt="Windows 11 in a CardBox window">

</div>

## ⬇️ Download / Scarica

**EN —** Grab the latest build from the [**v2.1.0 release**](https://github.com/LorenzoMontorsi/CardBox/releases/latest). The Guest Additions are built into every binary, so there is nothing else to download.

**IT —** Scarica l'ultima build dalla [**release v2.1.0**](https://github.com/LorenzoMontorsi/CardBox/releases/latest). Le Guest Additions sono incluse in ogni binario, quindi non serve scaricare altro.

| Platform / Piattaforma | File | Install / Installazione |
|---|---|---|
| Windows — per-user / per-utente | `CardBox-2.1.0-Setup.exe` | run it, no admin / eseguilo, senza amministratore |
| Windows — per-machine / per-macchina | `CardBox-2.1.0.msi` | `msiexec /i CardBox-2.1.0.msi /quiet` |
| Debian / Ubuntu | `cardbox_2.1.0_amd64.deb` | `sudo apt install ./cardbox_2.1.0_amd64.deb` |
| Fedora / RHEL | `cardbox-2.1.0-1.x86_64.rpm` | `sudo dnf install ./cardbox-2.1.0-1.x86_64.rpm` |
| openSUSE | `cardbox-2.1.0-1.x86_64.rpm` | `sudo zypper install --allow-unsigned-rpm ./cardbox-2.1.0-1.x86_64.rpm` |
| Any Linux / Linux portabile | `CardBox-2.1.0-x86_64.AppImage` | `chmod +x` and run / ed esegui |

- **Unsigned by design / Non firmato per scelta** — no paid certificate. On Windows, SmartScreen may warn: *More info → Run anyway* / *Ulteriori informazioni → Esegui comunque*.
- **Linux `/dev/kvm`** — if CardBox says that KVM is not available: `sudo usermod -aG kvm "$USER"`, then log back in. Many desktops, such as Linux Mint 27, do not need it / se CardBox dice che KVM non è disponibile, poi rifai il login. Su molti desktop, come Linux Mint 27, non serve.
- **Mac with Apple Silicon (M1, M2, …) / Mac con CPU Apple Silicon** — use [**CardBoxARM**](https://github.com/LorenzoMontorsi/CardBoxARM), which already has its own [release](https://github.com/LorenzoMontorsi/CardBoxARM/releases/latest) / usa [**CardBoxARM**](https://github.com/LorenzoMontorsi/CardBoxARM), che ha già la sua [release](https://github.com/LorenzoMontorsi/CardBoxARM/releases/latest).
- **Mac with Intel CPU / Mac con CPU Intel** — download `CardBox-0.1.0-macOS-x86_64.dmg` from the [**macOS Intel release**](https://github.com/LorenzoMontorsi/CardBox/releases/tag/macos-intel-v0.1.0) / scarica `CardBox-0.1.0-macOS-x86_64.dmg` dalla [**release macOS Intel**](https://github.com/LorenzoMontorsi/CardBox/releases/tag/macos-intel-v0.1.0).

---

# English

## Features

<table>
<tr>
<td width="33%" valign="top"><h3>⚡ Fast</h3>Hardware acceleration with WHP on Windows and KVM on Linux, up to 64 processors.</td>
<td width="33%" valign="top"><h3>🔒 Windows 11 ready</h3>UEFI, Secure Boot and TPM 2.0. It installs with no tricks.</td>
<td width="33%" valign="top"><h3>🖥️ Crisp display</h3>The resolution follows the window, one pixel for one pixel.</td>
</tr>
<tr>
<td valign="top"><h3>📁 Shared folders</h3>The folders you choose, read-only if you like. The rest of your computer stays out.</td>
<td valign="top"><h3>📸 Snapshots</h3>Even while running, without copying the disks. Save the state and resume from there.</td>
<td valign="top"><h3>🌐 Networking</h3>NAT with port forwarding, internal networks and host-only on every platform, plus bridged on Linux. No administrator rights.</td>
</tr>
<tr>
<td valign="top"><h3>📋 Clipboard &amp; files</h3>Copy and paste text in the directions you decide, and drag files from the host into the machine.</td>
<td valign="top"><h3>🔊 Audio</h3>Output and, if you allow it, the microphone.</td>
<td valign="top"><h3>💿 Guest Additions</h3>A single Setup installs everything on Windows 10 and 11 and on Linux; for Windows 7, 8 and 8.1 there is `Installa.cmd`. Signed drivers, no test mode.</td>
</tr>
</table>

## Getting started

Download a ready-made build from the [release](#-download--scarica), or build from source:

```sh
git clone https://github.com/LorenzoMontorsi/CardBox.git
cd CardBox
cargo build --release
./target/release/cardbox-gui
```

1. **Create** a machine and choose its memory and disk.
2. **Insert** the system ISO under *Storage*.
3. **Start**. Once the system is installed, insert the Guest Additions from the window's 💿 menu.

<details>
<summary><b>What you need to build</b></summary>

| | |
|---|---|
| **Windows** | Rust. For full speed, turn on the "Windows Hypervisor Platform" feature |
| **Linux** | Rust and `libfontconfig1-dev libxkbcommon-dev libwayland-dev libasound2-dev`. Your user must be in the `kvm` group |

</details>

<details>
<summary><b>Where the machine files live</b></summary>

In `~/CardBox VMs`. Change the folder with `--home` or the `CARDBOX_HOME` variable.

</details>

<details>
<summary><b>Where the shared folders show up</b></summary>

After the Guest Additions Setup: on Windows under drive `Z:`, on Linux under `/media/cardbox`.

</details>

## Where it runs

| Computer | Runs via | Status |
|---|---|:---:|
| Windows 64-bit | WHP | ✅ |
| Linux 64-bit | KVM | ✅ |
| Mac with Intel CPU | Hypervisor.framework (experimental) | ✅ |
| Mac with Apple Silicon | see [CardBoxARM](https://github.com/LorenzoMontorsi/CardBoxARM) | ✅ |
| 32-bit systems | interpreter | 🚧 |

The interpreter currently runs only 16-bit code: it does not boot modern systems.

**Tested as guests:** Windows 11, Windows 10 (32-bit), Windows 7, Linux Mint 27, Debian 13 (KDE).

**On Linux, what was tried on a real computer** (0.1.1, Linux Mint 27, Intel i7-4860HQ, KVM): Linux Mint 27, Windows 10 (32-bit) and Windows 11 installed from their ISOs, with sound, NAT networking, Guest Additions, shared clipboard, saved state and heavy load. The `.rpm` was installed on Fedora 45 and openSUSE Tumbleweed under WSL, on an AMD processor, and starts the demo machine with KVM; on Fedora also in a Wayland session (Weston). 0.1.3 was tried on KDE under Wayland (Nobara 42 live, with the Intel graphics and with a GeForce GTX 980M on nouveau), also through a sleep of the computer with two machines on; its packages start on Ubuntu 22.04 and Debian 13 as well: they need glibc 2.34 or later. 2.0.0 was tried there with Windows 7, 10 and 11: Guest Additions, clipboard, saved state and clock. GNOME under Wayland (Ubuntu 26.04 live) works too. Not tried yet: bridged networking.

**On Windows** (0.1.1, Windows 11 Pro, AMD Ryzen 7 7800X3D, WHP): Linux Mint 27 live from its ISO, with four processors, networking under heavy traffic, saved state and the clock right after it. The Guest Additions were tried in a 64-bit Windows 11 on Linux. With 2.0.0 also Windows 8 and 8.1 (64-bit), with their Guest Additions, clipboard and saved state, and Windows Vista (32-bit).

The interface is in English and Italian: the language is at the bottom right of the manager.


**Updates:** at the start the manager asks GitHub whether there is a new version, and says so at the bottom right. One click downloads it, checks its SHA-256 and installs it. Nothing about you or your machines is sent, and you can turn the check off there.

## Security

CardBox is free software: the whole source is here, anyone can read it and rebuild it. The Guest Additions programs are not signed — a signature needs a paid certificate — but they come with an honest name, icon and metadata, and are verifiable on VirusTotal.

<a href="https://www.virustotal.com/gui/file/14d658b859a1c69de68d73142d89c419c0ba219fe0f009a5abb3d86236757d7d">
  <img src="docs/img/virustotal.png" alt="Setup.exe on VirusTotal: 0/70" width="760">
</a>

- **Setup.exe** → [**0/70** on VirusTotal](https://www.virustotal.com/gui/file/14d658b859a1c69de68d73142d89c419c0ba219fe0f009a5abb3d86236757d7d): no antivirus flags it.
- **Setup-Linux** → [1/65 on VirusTotal](https://www.virustotal.com/gui/file/67d4a7c86984e7e9a7b9ac5b9a6607e7acd28a7077d9aa9e54767837467fdcc9): the only one flagging it is Microsoft Defender, an automatic detection (`Wacatac.B!ml`), notoriously among the most frequent false positives. It is moreover the *Windows* engine applied to a *Linux* binary (which would never run on Windows): ClamAV and all the others call it clean.

The links always show the current result. To check you have the original files:

```
Setup.exe    acc927f7a83c600c52966cdbae61b5945829f1b32b3ec252b8e9fc6f13e6fb7f
Setup-Linux  67d4a7c86984e7e9a7b9ac5b9a6607e7acd28a7077d9aa9e54767837467fdcc9
```

## License

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), your choice.

<details>
<summary><b>Third-party components</b></summary>

| Component | License |
|---|---|
| SeaBIOS, SeaVGABIOS | LGPL-3.0 |
| OVMF (edk2) | BSD-2-Clause-Patent |
| virtio-win drivers | BSD-3-Clause |
| SPICE agent for Windows | GPL-2.0-or-later |
| [WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos](https://github.com/winfsp/winfsp) | GPL-3.0 with a free-software exception |

Details in [firmware](firmware/README.md) and [guest-additions](guest-additions/README.md).

</details>

---

# Italiano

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
<td valign="top"><h3>🌐 Rete</h3>NAT con inoltro delle porte, reti interne e solo-host su ogni piattaforma, più con-ponte su Linux. Senza permessi di amministratore.</td>
</tr>
<tr>
<td valign="top"><h3>📋 Appunti e file</h3>Copia e incolla del testo nelle direzioni che decidi tu, e trascini i file dall'host nella macchina.</td>
<td valign="top"><h3>🔊 Audio</h3>Uscita e, se lo permetti, microfono.</td>
<td valign="top"><h3>💿 Guest Additions</h3>Un solo Setup installa tutto su Windows 10 e 11 e su Linux; per Windows 7, 8 e 8.1 c'è `Installa.cmd`. Driver firmati, niente modalità test.</td>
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

Scarica una build pronta dalla [release](#-download--scarica), oppure compila dai sorgenti:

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
| Mac con CPU Intel | Hypervisor.framework (sperimentale) | ✅ |
| Mac con Apple Silicon | vedi [CardBoxARM](https://github.com/LorenzoMontorsi/CardBoxARM) | ✅ |
| Sistemi a 32 bit | interprete | 🚧 |

L'interprete per ora esegue solo codice a 16 bit: non avvia i sistemi moderni.

**Provati come sistemi ospiti:** Windows 11, Windows 10 a 32 bit, Windows 7, Linux Mint 27, Debian 13 (KDE).

**Su Linux, che cosa è stato provato su un computer vero** (0.1.1, Linux Mint 27, Intel i7-4860HQ, KVM): Linux Mint 27, Windows 10 a 32 bit e Windows 11 installati dalle loro ISO, con audio, rete NAT, Guest Additions, appunti condivisi, stato salvato e carico pesante. L'`.rpm` è stato installato su Fedora 45 e openSUSE Tumbleweed in WSL, con un processore AMD, e avvia la macchina dimostrativa con KVM; su Fedora anche in una sessione Wayland (Weston). La 0.1.3 è stata provata su KDE in Wayland (Nobara 42 live, con la grafica Intel e con una GeForce GTX 980M su nouveau), anche attraverso uno stop del computer con due macchine accese; i suoi pacchetti partono anche su Ubuntu 22.04 e Debian 13: serve glibc 2.34 o successiva. La 2.0.0 è stata provata lì con Windows 7, 10 e 11: Guest Additions, appunti, stato salvato e orologio. Va anche GNOME in Wayland (Ubuntu 26.04 live). Non ancora provata: la rete con ponte.

**Su Windows** (0.1.1, Windows 11 Pro, AMD Ryzen 7 7800X3D, WHP): Linux Mint 27 live dalla sua ISO, con quattro processori, rete sotto traffico pesante, stato salvato e ora giusta subito dopo. Le Guest Additions sono state provate in un Windows 11 a 64 bit su Linux. Con la 2.0.0 anche Windows 8 e 8.1 (64 bit), con le loro Guest Additions, gli appunti e lo stato salvato, e Windows Vista (32 bit).

L'interfaccia è in italiano e in inglese: la lingua si sceglie in basso a destra nel manager.


**Aggiornamenti:** all'avvio il manager chiede a GitHub se c'è una nuova versione e lo dice in basso a destra. Con un clic la scarica, ne controlla lo SHA-256 e la installa. Non invia niente di te o delle tue macchine, e il controllo si disattiva da lì.

## Sicurezza

CardBox è software libero: il codice è tutto qui, chiunque può leggerlo e ricompilarlo. I programmi delle Guest Additions non sono firmati — una firma richiede un certificato a pagamento — ma si presentano con nome, icona e metadati onesti, e sono verificabili su VirusTotal.

<a href="https://www.virustotal.com/gui/file/14d658b859a1c69de68d73142d89c419c0ba219fe0f009a5abb3d86236757d7d">
  <img src="docs/img/virustotal.png" alt="Setup.exe su VirusTotal: 0/70" width="760">
</a>

- **Setup.exe** → [**0/70** su VirusTotal](https://www.virustotal.com/gui/file/14d658b859a1c69de68d73142d89c419c0ba219fe0f009a5abb3d86236757d7d): nessun antivirus lo segnala.
- **Setup-Linux** → [1/65 su VirusTotal](https://www.virustotal.com/gui/file/67d4a7c86984e7e9a7b9ac5b9a6607e7acd28a7077d9aa9e54767837467fdcc9): l'unico a segnalarlo è Microsoft Defender, con un rilevamento automatico (`Wacatac.B!ml`), notoriamente fra i falsi positivi più frequenti. È per di più il motore di *Windows* applicato a un binario *Linux* (che su Windows non girerebbe mai): ClamAV e tutti gli altri lo danno pulito.

I link mostrano sempre il risultato aggiornato. Per controllare di avere i file originali:

```
Setup.exe    acc927f7a83c600c52966cdbae61b5945829f1b32b3ec252b8e9fc6f13e6fb7f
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
