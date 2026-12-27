# prompt.md — avvio sul Mac

Stai continuando il progetto **CardBox** su un **MacBook Pro 2012 (Intel, Ivy Bridge)**, macOS Tahoe/OCLP, con `kern.hv_support=1` (Hypervisor.framework disponibile). Questo è il punto di ripresa di un lavoro già avviato.

## Passo 0 — Contesto completo e regole
1. **Leggi per intero la trascrizione della conversazione precedente**, così hai tutto il contesto di come siamo arrivati fin qui. È lunga (~20k voci): scaricala in locale e leggila a blocchi col tuo tool di lettura.
   ```
   curl -sL http://www.firefile.net/cLAUDE/cardbox-conversation.html -o ~/cardbox-conversation.html
   ```
   (Ragionamento interno omesso, output dei tool troncati, segreti redatti.)
2. Leggi **`CLAUDE.md`** per intero e **rispetta TUTTE le regole** (rispondi in italiano; commit solo a nome dell'utente senza attribuzione a Claude; contenuti GitHub bilingui EN+IT; `bash scripts/check.sh` in locale senza `CARGO_TARGET_DIR`; codice macOS separato, `machine.rs` intonso; firma ad-hoc dei binari; niente driver non firmati; niente dati personali a terzi). In caso di conflitto, `CLAUDE.md` vince su questo file.

## Contesto (già fatto, committato — commit `c1d5df3`)
Il backend **HVF** funziona: **Linux Mint 27 avvia il desktop Cinnamon completo, accelerato** (1280x800). Tutti i bug risolti in `crates/cardbox-vmm/src/backend/hvf.rs` (solo macOS). Vedi `CLAUDE.md §6`.

## OBIETTIVO
**Installare Linux Mint sul disco virtuale, riavviare, e verificare che il sistema INSTALLATO (non la live) parta fino al desktop.** Fallo in autonomia, verificando con gli screenshot — **non fare ping-pong** con l'utente.

## Passi operativi
1. **Build + firma** (entrambi i binari):
   ```
   cd ~/CardBox && source ~/.cargo/env
   cargo build --bin cardbox --bin cardbox-vm
   codesign --sign - --entitlements packaging/macos/cardbox.entitlements --force target/debug/cardbox
   codesign --sign - --entitlements packaging/macos/cardbox.entitlements --force target/debug/cardbox-vm
   ```
2. **Verifica la VM**: `./target/debug/cardbox info MintHvf` deve avere RAM 4096 MB, 1 CPU, un disco su slot 0 (`disk0.cbd`, 25 GB) e l'ISO Mint nel CD/DVD. Se manca il disco:
   ```
   ./target/debug/cardbox disk create "$HOME/CardBox VMs/MintHvf/disk0.cbd" --size 25000
   ./target/debug/cardbox attach MintHvf "$HOME/CardBox VMs/MintHvf/disk0.cbd" --slot 0
   ./target/debug/cardbox modify MintHvf --memory 4096
   ```
3. **Strada consigliata (GUI dal vivo):** lancia `CARDBOX_HVF=1 ./target/debug/cardbox-vm MintHvf` così la VM resta accesa in continuo. Concedi al Terminale il permesso **Registrazione schermo** per usare `screencapture`. Poi guida l'installazione cliccando dal vivo (come un umano), facendo `screencapture` tra un passo e l'altro. Per i click usa il mouse del Mac (`cliclick`/`osascript`) sulla finestra della GUI.
   - **In alternativa, headless:** usa il CLI con i flag `--click SECONDS:X:Y`, `--dclick SECONDS:X:Y`, `--screenshot FILE.bmp` (coordinate in pixel su 1280x800). Esempio per lanciare l'installer: `CARDBOX_HVF=1 ./target/debug/cardbox start MintHvf --accel hw --timeout 400 --dclick 280:119:62 --screenshot /tmp/s.bmp`.
4. **Tempi/coordinate accertati:** il boot della live è lento, il **desktop pieno con l'icona "Install Linux Mint" arriva verso ~270s**. L'icona è a **~(119, 62)**: doppio-click per lanciare Ubiquity. Il mouse assoluto (tablet USB) funziona. **`--save-after` NON funziona su HVF**: non contarci.
5. **Flusso installer Ubiquity (Mint 27):** Benvenuto/Lingua → Continua · Tastiera → Continua · Codec → Continua · **"Cancella il disco e installa Linux Mint"** → Installa ora → Conferma · Fuso → Continua · Utente: usa **nome `cardbox`, username `cardbox`, password `cardbox`** (attiva l'accesso automatico se c'è l'opzione) → Continua · copia file (~10-20 min) · **Riavvia ora**.
6. **Dopo l'installazione:** espelli il CD prima di riavviare — `./target/debug/cardbox cdrom MintHvf --eject` — poi avvia e **verifica che parta il sistema installato su disco** (schermata di login/desktop dell'utente, non la live).
7. **Mostra all'utente** uno screenshot del desktop installato e un riepilogo (cosa funziona, cosa no). Se qualcosa si rompe durante install/boot, diagnostica con `--screen` (console) e gli screenshot, correggi in `hvf.rs` se è un problema del backend (ricorda: solo macOS), ricompila+firma, riprova.

## Riferimenti
- `CLAUDE.md §7` ha tutti i dettagli del compito.
- Trascrizione completa della conversazione precedente (HTML): **http://www.firefile.net/cLAUDE/cardbox-conversation.html** (da leggere al Passo 0; copia locale in `~/cardbox-conversation.html`).
