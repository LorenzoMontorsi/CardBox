# tap-windows6

Driver della scheda di rete Ethernet virtuale **TAP-Windows** del progetto
OpenVPN, versione **9.27.0**. CardBox lo usa (solo su Windows) come presa di
rete sull'host per la modalità **host-only**: la macchina scrive i suoi frame
Ethernet sulla scheda TAP, che li porta all'host sullo stesso segmento isolato.

Il **con ponte (bridged)** su Windows non è offerto: servirebbe un driver di
filtro pacchetti non ridistribuibile o da firmare noi. È una funzione di
Linux/macOS; su Windows si usa NAT o solo-host.

Non è una VPN e non c'entra il programma OpenVPN: è solo il driver della
scheda virtuale, installato all'occorrenza al primo uso del solo-host.

| File | Ruolo |
|------|-------|
| `<arch>/tap0901.sys`, `tap0901.cat`, `OemVista.inf` | il driver e il suo catalogo, per amd64, i386 e arm64 |
| `<arch>/devcon.exe` | strumento Microsoft per installare il driver e creare la scheda |
| `tap-windows.h` | gli IOCTL del driver, per l'I/O dei frame |
| `licenze/tap-windows6-9.27.0.tar.xz` | i sorgenti completi, come chiede la GPL |
| `licenze/tap-windows6-COPYING.txt` | la licenza (GPL-2.0, header TAP anche MIT) |

Il driver (`tap0901.sys`/`.cat`) è **firmato da Microsoft** ("Windows Hardware
Compatibility Publisher", attestation/WHQL), quindi si installa con Secure Boot
attivo e senza modalità test, come i driver virtio delle Guest Additions.
`devcon.exe` è firmato da Microsoft Corporation. Nessun file è firmato da noi.

Licenza: GPL-2.0-or-later (OpenVPN Technologies e contributori). L'header
`tap-windows.h` è anche MIT. Codice preso, non modificato, dalla release
ufficiale OpenVPN; i binari sono quelli firmati distribuiti da OpenVPN.

SHA-256:

```
581dcaace05d5c1ac9512457ff50565aca5d904d2c209bd3fc369ca4d4a0d2b1  amd64/tap0901.sys
ee062e5ef2743ceab10c64830e4cefe52e35cc1ece85947ac4e61ddd1c0b05f7  amd64/tap0901.cat
1327ab3a8c50691f04bea8e2ca356c5b604092a719e219464f8cc4b42e192de9  amd64/OemVista.inf
bee3a63db18565ab77ad5714594b658c1d47c7e475009b25d430df9ed634ea46  amd64/devcon.exe
687d4b333e4f13dbe3991a902d26f7427beea4c2609f06b51f76e317782efa6a  i386/tap0901.sys
5aab9adb75766ce8e64791591f3516526da730d9bce217101aad5619d936bfbf  i386/tap0901.cat
1d9a9d04dfa10be813060639c2433ad495591b89fbcbb63e8186a64cc0542445  i386/OemVista.inf
3b634bbd2e20c407cf1e84cec1c0c478dc9108f664d01981ad6a6de03c0f46fa  i386/devcon.exe
07bf2e9b3abd1b040970851aa4f55473144ada2fe7eccca11729c9a6fc7cda6c  arm64/tap0901.sys
28821d476a4708b2e530d9952ca6b13b7af10cd8d1b6a953f72a6056727cac07  arm64/tap0901.cat
87a47a05eab6428efbafc7324366fe951a3b5f0693247736b2c75d7d3adda891  arm64/OemVista.inf
ce0e5282e85e541c9fb2e3fa0a5976edf3262c592d1870fe491b8a5376a2ee2f  arm64/devcon.exe
feb886f22c393dfeee51b214c20c732429250ca60fb64e029abad41d2209d038  tap-windows.h
893fe97734d8b3c820d5d0d4dedc6e5111596ab8a7680bb8f65912e81ea37a1c  licenze/tap-windows6-9.27.0.tar.xz
```
