muxterm (GPUI) for Windows x86_64
=================================

Requirements
------------
- Windows 10 1809+ (ConPTY) or Windows 11
- A Vulkan or D3D12 capable GPU driver (software rendering works)

Install
-------
- The installer lets you choose the install directory.
- Default mode installs for the current user, so no UAC prompt is required.
  Choose "install for all users" in the wizard to install under Program Files.
- Start Menu entry: Muxterm
- Optional desktop shortcut (unchecked by default).

Usage
-----
- Launch from the Start Menu or muxterm.exe.
- `muxterm.exe --help` and `muxterm.exe tui` work from a terminal. The exe
  uses the Windows GUI subsystem, so cmd.exe/PowerShell return the prompt
  immediately even though output is still printed. Git Bash and Windows
  Terminal keep the process attached.
- Local panes run through ConPTY (default shell: %COMSPEC%).
- Herdr works locally through its Windows named pipe
  (\\.\pipe\<name>); the endpoint is discovered from `herdr status --json`.
- tmux is a Unix program: use an SSH target (Windows -> Linux) for tmux
  sessions. SSH targets also carry Herdr and image paste.
- The exe carries the app icon (embedded by build.rs). dev.muxterm.app.png is
  only needed for manual shortcuts you create yourself.

Uninstall
---------
- Settings > Apps > Installed apps > Muxterm > Uninstall, or the Start Menu
  uninstall entry.
- The uninstaller removes the installed files and shortcuts. It asks whether
  to also delete user configuration (%APPDATA%\muxterm) and cache
  (%LOCALAPPDATA%\muxterm); the default is No.

Updating
--------
- The built-in updater uses the ZIP release asset, not this installer.
- Installing a newer setup over an existing install keeps the chosen directory.
