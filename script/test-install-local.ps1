#Requires -Version 7.2
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\install-local.ps1"

function Assert-InstallResult([bool]$Condition, [string]$Message) {
    if (!$Condition) { throw $Message }
}

function Assert-InstallFailure([scriptblock]$Action, [string]$Expected) {
    try {
        & $Action
    } catch {
        if ($_.Exception.Message -notlike "*$Expected*") { throw }
        return
    }
    throw "Expected failure containing '$Expected'"
}

$root = Join-Path ([IO.Path]::GetTempPath()) ("zed-my-test-" + [guid]::NewGuid().ToString('N'))
$programs = Join-Path $root 'Programs'
$menu = Join-Path $root 'Start Menu'
$executable = "$programs\Zed My\ZedMy.exe"
$legacyExecutable = "$programs\Zed My\Zed.exe"
$state = @{ Version = 'first'; Running = $false; Confirm = $false; Closes = 0; Restarts = 0; Prompts = 0 }

function New-ZedLocalPackage([string]$Destination) {
    if (!$state.Version) { throw 'Build failed' }
    [IO.File]::WriteAllText("$Destination\ZedMy.exe", $state.Version)
}

function Get-InstalledZedProcess([string[]]$Executables) {
    Assert-InstallResult ($executable -in $Executables -and $legacyExecutable -in $Executables) 'Missing executable during process detection'
    if ($state.Running) {
        [pscustomobject]@{ MainWindowHandle = [IntPtr]1 }
    } elseif ($state.Worker) {
        $worker = [pscustomobject]@{ MainWindowHandle = [IntPtr]::Zero }
        $worker | Add-Member -MemberType ScriptMethod -Name WaitForExit -Value {
            $state.Worker = $false
            return $true
        }
        return $worker
    }
}

function Confirm-ZedInstall {
    $state.Prompts++
    return $state.Confirm
}

function Close-InstalledZed {
    $state.Closes++
    if (!$state.CancelSave) { $state.Running = $false }
}

function Start-InstalledZed([string]$Executable) {
    Assert-InstallResult ($Executable -eq "$programs\Zed My\ZedMy.exe") 'Restarted the legacy executable'
    Assert-InstallResult ([IO.File]::ReadAllText($Executable) -eq $state.Version) 'Restarted the wrong version'
    $state.Restarts++
    $state.Running = $true
}

[void](New-Item -ItemType Directory -Path $root)
try {
    [void](New-Item -ItemType Directory -Path $menu)
    $page = New-ZedInstallDialog
    Assert-InstallResult ([System.Windows.Forms.Application]::RenderWithVisualStyles) 'Windows cannot show the task dialog'
    Assert-InstallResult ($page.Buttons[0].Text -eq '閉じてインストール' -and $page.Buttons[1].Text -eq 'キャンセル') 'Unexpected button labels'
    Assert-InstallResult ($page.AllowCancel -and $page.DefaultButton -eq $page.Buttons[1]) 'Closing must be opt-in'

    Install-ZedLocal $programs $menu
    $shell = New-Object -ComObject WScript.Shell
    $link = $shell.CreateShortcut("$menu\Zed My.lnk")
    Assert-InstallResult ($link.TargetPath -eq $executable) 'Wrong shortcut target'
    Assert-InstallResult ($link.IconLocation -eq "$programs\Zed My\app-icon.ico,0") 'Wrong shortcut icon'
    Assert-InstallResult ($state.Prompts -eq 0 -and $state.Restarts -eq 0) 'A fresh install must not prompt or launch'

    Rename-Item -LiteralPath $executable -NewName 'Zed.exe'
    $link.TargetPath = $legacyExecutable
    $link.Save()
    $state.Running = $true
    $state.Version = $null
    Assert-InstallFailure { Install-ZedLocal $programs $menu } 'Build failed'
    Assert-InstallResult ($state.Prompts -eq 0) 'Prompted before the build succeeded'

    $state.Version = 'second'
    Install-ZedLocal $programs $menu
    Assert-InstallResult ($state.Prompts -eq 1 -and $state.Closes -eq 0 -and $state.Restarts -eq 0) 'Cancellation affected the running app'
    Assert-InstallResult ([IO.File]::ReadAllText($legacyExecutable) -eq 'first') 'Cancellation changed the installation'
    Assert-InstallResult ($shell.CreateShortcut("$menu\Zed My.lnk").TargetPath -eq $legacyExecutable) 'Cancellation changed the shortcut'

    $state.Confirm = $true
    $state.CancelSave = $true
    Assert-InstallFailure { Install-ZedLocal $programs $menu } 'プロセスが残っている'
    Assert-InstallResult ([IO.File]::ReadAllText($legacyExecutable) -eq 'first' -and $state.Restarts -eq 0) 'Updated while still running'

    $state.CancelSave = $false
    $state.Worker = $true
    Install-ZedLocal $programs $menu
    Assert-InstallResult (!$state.Worker) 'Did not wait for a late worker'
    Assert-InstallResult (!(Test-Path -LiteralPath $legacyExecutable)) 'Legacy executable was left behind'
    Assert-InstallResult ($shell.CreateShortcut("$menu\Zed My.lnk").TargetPath -eq $executable) 'Shortcut was not migrated'
    Assert-InstallResult ($state.Closes -eq 2 -and $state.Restarts -eq 1) 'Expected a single restart after updating'

    $state.Running = $false
    $state.Version = 'third'
    Install-ZedLocal $programs $menu
    Assert-InstallResult ($state.Prompts -eq 3 -and $state.Restarts -eq 1) 'An idle update must not prompt or launch'

    $link.TargetPath = "$root\Another app.exe"
    $link.Save()
    Assert-InstallFailure { Install-ZedLocal $programs $menu } '別のアプリ'
    Assert-InstallResult ($shell.CreateShortcut("$menu\Zed My.lnk").TargetPath -eq "$root\Another app.exe") 'Replaced an unrelated shortcut'

    $state.Version = 'fourth'
    function New-ZedShortcut {
        $link = [pscustomobject]@{}
        $link | Add-Member -MemberType ScriptMethod -Name Save -Value { throw 'Shortcut failed' }
        return $link
    }
    Assert-InstallFailure { Install-ZedLocal $programs $menu } 'Shortcut failed'
    Assert-InstallResult ([IO.File]::ReadAllText($executable) -eq 'third') 'Failed to restore the previous version'
    Assert-InstallResult (@(Get-ChildItem -LiteralPath $programs -Force).Count -eq 1) 'Staging files were left behind'

    [void](New-Item -ItemType Directory -Path "$root\Unmanaged\Zed My")
    Assert-InstallFailure { Install-ZedLocal "$root\Unmanaged" $menu } '管理していない'
    Write-Host 'Local install tests passed.'
} finally {
    if ([IO.Path]::GetDirectoryName($root) -eq [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetTempPath())) {
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}
