#Requires -Version 7.2
[CmdletBinding()]
param()

function New-ZedInstallDialog {
    Add-Type -AssemblyName System.Windows.Forms
    [System.Windows.Forms.Application]::EnableVisualStyles()
    $page = [System.Windows.Forms.TaskDialogPage]::new()
    $page.Caption = 'Zed My のインストール'
    $page.Heading = 'Zed My が起動しています'
    $page.Text = 'Zed My を閉じて更新します。インストールが完了したら、自動的に再起動します。'
    $page.AllowCancel = $true
    $page.Buttons.Add([System.Windows.Forms.TaskDialogButton]::new('閉じてインストール'))
    $page.Buttons.Add([System.Windows.Forms.TaskDialogButton]::new('キャンセル'))
    $page.DefaultButton = $page.Buttons[1]
    return $page
}

function Confirm-ZedInstall {
    $page = New-ZedInstallDialog
    return [System.Windows.Forms.TaskDialog]::ShowDialog($page) -eq $page.Buttons[0]
}

function Get-InstalledZedProcess([string[]]$Executables) {
    foreach ($path in $Executables) {
        $name = [IO.Path]::GetFileNameWithoutExtension($path)
        [Diagnostics.Process]::GetProcessesByName($name) | Where-Object {
            $_.Path -eq $path -and !$_.HasExited
        }
    }
}

function Close-InstalledZed([Diagnostics.Process[]]$Processes) {
    $requested = [Collections.Generic.HashSet[IntPtr]]::new()
    $timer = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        $running = $false
        foreach ($process in $Processes) {
            $process.Refresh()
            if ($process.HasExited) { continue }
            $running = $true
            # SVN workers use the same binary. Let the GUI shut them down, and never repeat
            # a close request when a user cancels a save prompt.
            $window = $process.MainWindowHandle
            if ($window -ne [IntPtr]::Zero -and $requested.Add($window)) {
                if (!$process.CloseMainWindow() -and !$process.HasExited) {
                    throw 'Zed My に終了を依頼できなかったため、更新を中止しました。'
                }
            }
        }
        if (!$running) { return }
        if ($timer.Elapsed.TotalSeconds -ge 90) {
            throw 'Zed My の終了を確認できなかったため、更新を中止しました。保存確認や実行中の処理を確認してください。'
        }
        Start-Sleep -Milliseconds 200
    }
}

function New-ZedLocalPackage([string]$Destination) {
    # Keep the compiler's environment out of the caller and the restarted editor.
    & "$PSHOME\pwsh.exe" -NoProfile -NonInteractive -File "$PSScriptRoot\lib\build-local-windows.ps1" -Destination $Destination
    if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath "$Destination\ZedMy.exe" -PathType Leaf)) {
        throw 'ビルドまたはファイルの準備に失敗したため、インストールを中止しました。'
    }
}

function New-ZedShortcut([string]$Shortcut, [string]$Executable, [string]$LegacyExecutable) {
    $shell = New-Object -ComObject WScript.Shell
    $link = $shell.CreateShortcut($Shortcut)
    if ($link.TargetPath -and $link.TargetPath -notin $Executable, $LegacyExecutable) {
        throw "別のアプリのショートカットが存在します。$Shortcut"
    }
    $link.TargetPath = $Executable
    $link.WorkingDirectory = Split-Path -Parent $Executable
    $link.IconLocation = (Join-Path $link.WorkingDirectory 'app-icon.ico') + ',0'
    return $link
}

function Start-InstalledZed([string]$Executable) {
    Start-Process -FilePath $Executable -WorkingDirectory (Split-Path -Parent $Executable)
}

function Install-ZedLocal([string]$Programs, [string]$StartMenu) {
    $ErrorActionPreference = 'Stop'
    $Programs = [IO.Path]::GetFullPath($Programs)
    $installation = Join-Path $Programs 'Zed My'
    $executable = Join-Path $installation 'ZedMy.exe'
    $legacyExecutable = Join-Path $installation 'Zed.exe'
    $executables = @($executable, $legacyExecutable)
    $shortcut = New-ZedShortcut (Join-Path $StartMenu 'Zed My.lnk') $executable $legacyExecutable
    $marker = '.zed-my-install'
    $updating = Test-Path -LiteralPath $installation
    if ($updating) {
        $folder = Get-Item -LiteralPath $installation -Force
        if ($folder.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
            !(Test-Path -LiteralPath "$installation\$marker" -PathType Leaf)) {
            throw "このスクリプトが管理していないフォルダは上書きできません。$installation"
        }
    }

    # Keep both directories on the same volume so publishing only requires renames.
    $work = Join-Path $Programs ('.zed-my-' + [guid]::NewGuid().ToString('N'))
    $staging = Join-Path $work 'new'
    $backup = Join-Path $work 'previous'
    $installed = $false
    [void](New-Item -ItemType Directory -Path $work)
    try {
        [void](New-Item -ItemType Directory -Path $staging)
        New-ZedLocalPackage $staging
        [void](New-Item -ItemType File -Path "$staging\$marker")

        $processes = @(Get-InstalledZedProcess $executables)
        $restart = $processes.Where({ $_.MainWindowHandle -ne [IntPtr]::Zero }).Count -gt 0
        if ($restart) {
            if (!(Confirm-ZedInstall)) {
                Write-Host 'インストールをキャンセルしました。'
                return
            }
            Close-InstalledZed $processes
            # A worker can start after the dialog opens. Only wait for it, never
            # send a close request to a new process the user didn't approve.
            foreach ($remaining in @(Get-InstalledZedProcess $executables)) {
                if ($remaining.MainWindowHandle -eq [IntPtr]::Zero) {
                    [void]$remaining.WaitForExit(5000)
                }
            }
        }
        if (Get-InstalledZedProcess $executables) {
            throw 'Zed My のプロセスが残っているため、更新を中止しました。'
        }

        if ($updating) {
            [IO.Directory]::Move($installation, $backup)
        }
        $published = $false
        try {
            [IO.Directory]::Move($staging, $installation)
            $published = $true
            $shortcut.Save()
            $installed = $true
        } catch {
            if ($published) {
                [IO.Directory]::Move($installation, $staging)
            }
            if ($updating) {
                [IO.Directory]::Move($backup, $installation)
            }
            throw
        }

        Write-Host "Zed My をインストールしました。$executable"
        if ($restart) {
            Start-InstalledZed $executable
        }
    } finally {
        if (!$installed -and [IO.Directory]::Exists($backup)) {
            Write-Warning "以前のバージョンを自動で復元できませんでした。退避先は $backup です。"
        } elseif ([IO.Path]::GetDirectoryName($work) -eq $Programs) {
            Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction Continue
        }
    }
}

if ($MyInvocation.InvocationName -ne '.') {
    $ErrorActionPreference = 'Stop'
    if (!$IsWindows) { throw 'Zed My のインストールには Windows が必要です。' }
    $created = $false
    $lock = [Threading.Mutex]::new($false, 'Local\ZedMy-Install', [ref]$created)
    try {
        if (!$created) { throw 'Zed My のインストールはすでに実行中です。' }
        $programs = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Programs'
        $startMenu = [Environment]::GetFolderPath('Programs')
        Install-ZedLocal $programs $startMenu
    } finally {
        $lock.Dispose()
    }
}
