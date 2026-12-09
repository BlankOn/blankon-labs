# BlankOn Labs for Windows

A native Windows app for teachers. It manages a BlankOn Labs room from a
Windows PC. It is a second client of the master's gRPC `Admin` service
(`crates/proto/proto/lab.proto`), next to the GTK app in `crates/gui`, and
uses the same plain wording.

It is built with WPF on .NET 10 and [WPF-UI](https://github.com/lepoco/wpfui) 4.x
for the Fluent look: Mica, NavigationView, cards, InfoBars, ContentDialogs
and Snackbars.

## Layout

| Project | What it is | Runs on |
|---|---|---|
| `BlankOnLabs.Core` | Everything without a UI. It has the generated gRPC client and `MasterClient`, TLS, `Connector` (addresses, then UDP discovery), the connection file and its store, `DeployFlow`, the RFB (VNC) client, keysyms, and `Fmt`/`Texts` strings. | any (`net10.0`) |
| `BlankOnLabs.Core.Tests` | xUnit tests. Includes an in-process fake master (Kestrel with mutual TLS) and fake VNC servers. | any |
| `BlankOnLabs` | The WPF app: MainWindow, the pages in `Views/`, dialogs in `Dialogs/`, view models in `ViewModels/`, and the VM screen in `Display/`. | Windows 10 1809+ |
| `BlankOnLabs.Probe` | A console check. It connects with a connection file and prints what the app would show. | any |

## Building

Install the .NET 10 SDK, then:

```sh
dotnet build windows/BlankOnLabs.sln         # builds everything, on Linux too (EnableWindowsTargeting)
dotnet test  windows/BlankOnLabs.Core.Tests  # runs anywhere
```

The WPF app compiles on Linux but runs only on Windows.

### Publishing the app (on Windows or Linux)

```sh
# One self-contained .exe folder (no .NET install needed on the teacher's PC):
dotnet publish windows/BlankOnLabs -c Release -r win-x64 --self-contained -p:PublishSingleFile=true -o out/win-x64

# Smaller, needs the .NET 10 Desktop Runtime installed:
dotnet publish windows/BlankOnLabs -c Release -r win-x64 --self-contained false -o out/win-x64-fd
```

## Getting a connection file

On the master, the lab admin runs:

```sh
sudo blankonlabs-ctl teacher add budi --out budi.blankonlabs
```

The teacher opens the app and clicks **Import Connection File…**. They can
also double-click or drag the file onto `BlankOnLabs.exe`, because the first
command-line argument is imported.

The file is copied to `%APPDATA%\BlankOnLabs\<id>.connection.json`. Its
private key is protected with DPAPI for the current Windows user. The address
that last worked is remembered.

## Connecting

1. Try the last address that worked, then each address in the file. The TLS
   name is always `blankonlabs-master`, and the master must present a certificate
   signed by the lab's CA from the file. The app's client certificate is the
   teacher's key.
2. If none of those answer, broadcast `BLANKONLABS? 1` on UDP 7444. The app
   accepts only answers whose `ca=` is the SHA-256 of this lab's CA. Other
   labs on the same network are ignored.
3. While connected, `Watch` drives live updates. If the connection drops, the
   app goes back to step 1 every few seconds.

## Probe

```sh
dotnet run --project windows/BlankOnLabs.Probe -- budi.blankonlabs [--address host:port]... [--watch secs] [--discover] [--discover-at ip:port]
```

The Probe prints the connection steps, WhoAmI, computers by room, the PIN,
VMs and snapshots, deploys and jobs. It can then watch events for a few
seconds. `--discover` lists every discovery answer and says whether each one
is this lab.

## Not yet tried on Windows

The Linux build compiles every XAML file and checks every `SymbolRegular`
name and theme resource key. Nothing in the UI has run yet. Check these first:

- **Client certificate with SChannel.** The PEM key is re-imported through
  PKCS#12, because SChannel will not use an ephemeral key. If the TLS
  handshake fails with "no credentials", look at
  `ConnectionFile.LoadClientCertificate`.
- **DPAPI store.** Not exercised by the tests; they use a stand-in protector.
- **ContentDialog behaviour.** These rely on WPF-UI 4.3:
  - forms stay open on errors by cancelling `Closing`;
  - dialogs that have only a Close button;
  - replacing a dialog's content while it is open (the Add Computers pages).
- **Guest cursor.** Built as an in-memory `.cur` (32-bit BGRA). If WPF rejects
  it, the app falls back to the arrow.
- **Keyboard on non-US layouts.** Keys are sent as keysyms of the unshifted
  character for the current layout (`MapVirtualKey`). AltGr and dead keys may
  need work. Ctrl+Alt+Del is a toolbar button.
- **Windows Firewall.** The first broadcast may raise a firewall prompt.
  Discovery replies can be dropped until the app is allowed on private
  networks. Direct addresses are not affected.
- **NavigationView start-up.** The app navigates to Computers when it first
  becomes connected. If the page area stays blank, look at that step.
- **NumberBox in New VM.** `Value` is `double?` and the view model uses
  `double`. Clearing a box leaves the previous number in the view model, and
  the request clamps every value anyway.
