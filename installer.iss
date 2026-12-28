; Makes the installer: ISCC /DVersion=0.1.0 /DExe=target\release\shessh.exe installer.iss
; Installs for one person, so it never asks for an administrator. Uninstalling leaves the vault alone.

[Setup]
; Windows matches updates to the installed app by this, so it must never change.
AppId={{361AEEC0-2B2B-4DDF-9557-8673389E4DDE}
AppName=SheSSH
AppVersion={#Version}
AppPublisher=ssamjh
AppPublisherURL=https://github.com/ssamjh/SheSSH
VersionInfoVersion={#Version}
DefaultDirName={autopf}\SheSSH
PrivilegesRequired=lowest
DisableProgramGroupPage=yes
DisableDirPage=auto
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
SetupIconFile=assets\icon.ico
UninstallDisplayIcon={app}\shessh.exe
WizardStyle=modern
SolidCompression=yes
OutputDir=.
OutputBaseFilename=SheSSH-Setup

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "{#Exe}"; DestDir: "{app}"; DestName: "shessh.exe"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\SheSSH"; Filename: "{app}\shessh.exe"
Name: "{autodesktop}\SheSSH"; Filename: "{app}\shessh.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\shessh.exe"; Description: "{cm:LaunchProgram,SheSSH}"; Flags: nowait postinstall skipifsilent
