# Installing CoreFerry: instructions for AI agents

You are an AI agent (Claude Code, Codex, or similar) asked to install CoreFerry on the user's Linux
computer. CoreFerry runs macOS in a VM and shows its apps as Linux windows. Follow these steps in
order. Each one says what it does, so you can tell the user.

## Rules

- **Ask before every `sudo`**, and say what it is for. Never store or echo the user's passwords; pass
  them through a file only the user can read (`chmod 600`) and delete it afterwards.
- **One step needs the user's hands: installing macOS** in the VM's window (step 5). Tell them
  clearly when it is their turn, and wait until they say macOS shows its desktop. Do not click
  through Apple's installer or its setup screens yourself unless the user asks you to and you have a
  computer-use tool.
- Downloads come from Apple (macOS) and from the CoreFerry and reims-vgpu projects only.
- When a step fails, show the user its output and stop. Do not work around a failure by changing
  system settings the steps do not mention.

## 1. Check the computer

CoreFerry needs:
- x86-64 Linux with **KVM** (`/dev/kvm` usable by the user) and a **Vulkan GPU**;
- a graphical desktop (the AppImage brings its own GTK 4 and libadwaita);
- `mtools`, `fdisk`, `python3`, OpenSSH (`ssh`, `ssh-keygen`), `curl`;
- about **80 GB** free in `~/.local/share` for the VM.

Install missing packages with the distribution's package manager (ask first: it needs sudo). For
example on Fedora: `sudo dnf install mtools util-linux python3 openssh-clients curl`; on Debian or
Ubuntu: `sudo apt install mtools fdisk python3 openssh-client curl`.

## 2. Install reims-vgpu (reims-ctl)

CoreFerry's VM runs on [reims-vgpu](https://github.com/steelbrain/reims-vgpu): its `reims-ctl` makes,
starts and stops macOS VMs on QEMU with GPU acceleration. If `reims-ctl --version` already works,
skip this step. Otherwise follow reims-vgpu's README to build and install it (it builds QEMU; this
takes a while and needs sudo for packages). Then check: `reims-ctl doctor`.

## 3. Get CoreFerry

Either download the latest `CoreFerry-x86_64.AppImage`:

```sh
curl -fLO https://github.com/Stem-LG/CoreFerry/releases/latest/download/CoreFerry-x86_64.AppImage
```

or build it:

```sh
git clone https://github.com/Stem-LG/CoreFerry CoreFerry && cd CoreFerry
# needs Rust (rustup.rs), gtk4 and libadwaita 1.6+ development packages, squashfs-tools, and an
# RPM-based system (Fedora) for the bundled libraries' notices
RUNTIME_FROM=/path/to/any/type-2.AppImage sh scripts/build-appimage.sh
#   or: APPIMAGE_RUNTIME=/path/to/runtime-x86_64 (github.com/AppImage/type2-runtime/releases)
```

Then install it into `~/AppImages`, with its desktop entry (it shows in the app grid):

```sh
chmod +x CoreFerry-x86_64.AppImage
./CoreFerry-x86_64.AppImage install
```

From here on, `coreferry` means `~/AppImages/CoreFerry.AppImage`.

## 4. Make the VM

```sh
coreferry setup check
coreferry setup create            # options: --name N --cpus N --memory GB --disk GB
```

`create` makes a VM named `coreferry`, downloads macOS's installer from Apple (about 1 GB), points
the VM's display and frames where CoreFerry reads them, and turns System Integrity Protection off in
the VM (CoreFerry's agent needs it for its permissions). It prints its progress; it takes minutes.
Tell the user that installing macOS means accepting Apple's software license.

## 5. The user installs macOS

```sh
coreferry setup open-installer
```

The VM's window opens on macOS Recovery. Give the user these steps and wait for them:

1. **Disk Utility**: select the empty disk, **Erase** it as **APFS**, named **Macintosh HD**. Quit
   Disk Utility.
2. **Reinstall macOS Tahoe** onto Macintosh HD. It downloads macOS and restarts a few times:
   about an hour.
3. The setup screens: choose a **US keyboard** layout, create an account (an Apple ID is optional).
4. Tell you when the macOS desktop shows.

## 6. Let CoreFerry in

Ask the user for their macOS account's password (for signing in at startup and for `sudo` once).
Have them put it in a file only they can read, for example:

```sh
install -m 600 /dev/null ~/.coreferry-pw && read -rs -p "macOS password: " p && printf '%s' "$p" > ~/.coreferry-pw; unset p
```

Then:

```sh
coreferry setup connect --type --password-file ~/.coreferry-pw
rm -f ~/.coreferry-pw
```

`connect` serves a setup script to the VM, opens Terminal in the Mac and types
`curl -s 10.0.2.2:PORT/s|sudo sh` with the password (US layout). The script turns SSH on with
CoreFerry's key, lets the account use sudo without a password, signs it in at startup and keeps the
Mac awake. CoreFerry then installs its agent over SSH and grants it Screen Recording and
Accessibility. If typing fails (another keyboard layout, a password with other characters), run
`coreferry setup connect` without `--type`: it prints the command for the user to type in the Mac's
Terminal, and waits.

It ends with `… is ready`. Close the VM's window's macOS session by shutting it down from the
CoreFerry window, or with `reims-ctl stop coreferry`.

## 7. Check it works

```sh
coreferry --start-apps        # boots macOS with no window (or open CoreFerry and press "Start for Apps Only")
coreferry --open Calculator   # Calculator shows as a Linux window within a minute
coreferry --close Calculator
coreferry --shut-down
```

Tell the user: CoreFerry is in their app grid; its Apps page opens Mac apps as Linux windows, and
opening one while macOS is off boots it with no desktop window.

## Optional: shared folders

Not part of setup yet. The Mac's home can be mounted on Linux over SSH without sudo
(`sshfs coreferry-coreferry: ~/Mac`, from the `fuse-sshfs` or `sshfs` package). Sharing Linux's home
into the Mac needs an NFS export (sudo); ask the user before setting one up.
