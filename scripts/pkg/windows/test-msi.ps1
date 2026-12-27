param(
    [Parameter(Mandatory = $true)]
    [string]$MsiPath
)

$ErrorActionPreference = 'Stop'
$installer = New-Object -ComObject WindowsInstaller.Installer
$database = $installer.GetType().InvokeMember('OpenDatabase', 'InvokeMethod', $null, $installer, @((Resolve-Path $MsiPath).Path, 0))

function Get-MsiRows {
    param([string]$Query)
    $view = $database.GetType().InvokeMember('OpenView', 'InvokeMethod', $null, $database, @($Query))
    try {
        [void]$view.GetType().InvokeMember('Execute', 'InvokeMethod', $null, $view, $null)
        while ($record = $view.GetType().InvokeMember('Fetch', 'InvokeMethod', $null, $view, $null)) {
            $count = $record.GetType().InvokeMember('FieldCount', 'GetProperty', $null, $record, $null)
            $values = for ($index = 1; $index -le $count; $index++) {
                $record.GetType().InvokeMember('StringData', 'GetProperty', $null, $record, @($index))
            }
            [pscustomobject]@{ Values = $values }
        }
    } finally {
        [void]$view.GetType().InvokeMember('Close', 'InvokeMethod', $null, $view, $null)
    }
}

$services = @(Get-MsiRows 'SELECT `Name`, `Component_` FROM `ServiceInstall`')
$service = @($services | Where-Object { $_.Values[0] -eq 'gruxi' })
if ($service.Count -ne 1) {
    throw 'MSI must install exactly one gruxi service.'
}
$serviceComponent = $service[0].Values[1]

$registry = @(Get-MsiRows 'SELECT `Root`, `Key`, `Name`, `Value`, `Component_` FROM `Registry`')
$workDir = @($registry | Where-Object {
    $_.Values[0] -eq '2' -and $_.Values[1] -eq 'SYSTEM\CurrentControlSet\Services\gruxi\Parameters' -and
    $_.Values[2] -eq 'WorkDir' -and $_.Values[3] -eq '[INSTALLFOLDER]' -and $_.Values[4] -eq $serviceComponent
})
if ($workDir.Count -ne 1) {
    throw 'MSI must create the qsu service Parameters key with the installation directory before starting the service.'
}
$eventSource = @($registry | Where-Object {
    $_.Values[0] -eq '2' -and $_.Values[1] -eq 'SYSTEM\CurrentControlSet\Services\EventLog\Application\gruxi' -and
    $_.Values[2] -eq 'EventMessageFile' -and $_.Values[3] -eq '[#GruxiExe]' -and $_.Values[4] -eq $serviceComponent
})
if ($eventSource.Count -ne 1) {
    throw 'MSI must register the Gruxi event log source.'
}

$sequence = @(Get-MsiRows 'SELECT `Action`, `Sequence` FROM `InstallExecuteSequence`')
$writeRegistry = @($sequence | Where-Object { $_.Values[0] -eq 'WriteRegistryValues' })
$startServices = @($sequence | Where-Object { $_.Values[0] -eq 'StartServices' })
if ($writeRegistry.Count -ne 1 -or $startServices.Count -ne 1 -or
    [int]$writeRegistry[0].Values[1] -ge [int]$startServices[0].Values[1]) {
    throw 'MSI must write service registry values before starting services.'
}

$components = @(Get-MsiRows 'SELECT `Component`, `Condition` FROM `Component`')
$application = @($components | Where-Object { $_.Values[0] -eq $serviceComponent })
if ($application.Count -ne 1 -or $application[0].Values[1]) {
    throw 'The service component must install without a user-selected condition.'
}
$firewall = @(Get-MsiRows 'SELECT `Port`, `Protocol`, `Program`, `Profile`, `Component_`, `RemoteAddresses` FROM `Wix5FirewallException`')
foreach ($port in @('80', '443', '8000')) {
    $rule = @($firewall | Where-Object {
        $_.Values[0] -eq $port -and $_.Values[1] -eq '6' -and $_.Values[2] -eq '[#GruxiExe]' -and
        $_.Values[3] -eq '2147483647' -and $_.Values[4] -eq $serviceComponent -and $_.Values[5] -eq '*'
    })
    if ($rule.Count -ne 1) {
        throw "MSI must install one unconditional, all-profile TCP rule for Gruxi on port $port."
    }
}

$uiSequence = @(Get-MsiRows 'SELECT `Action`, `Condition`, `Sequence` FROM `InstallUISequence`')
$execute = @($uiSequence | Where-Object { $_.Values[0] -eq 'ExecuteAction' })
$passwordDialog = @($uiSequence | Where-Object { $_.Values[0] -eq 'GruxiPasswordDlg' })
$exitDialog = @($uiSequence | Where-Object { $_.Values[0] -eq 'ExitDialog' })
if ($execute.Count -ne 1 -or $passwordDialog.Count -ne 1 -or $exitDialog.Count -ne 1 -or
    [int]$passwordDialog[0].Values[2] -le [int]$execute[0].Values[2] -or
    $exitDialog[0].Values[2] -ne '-1' -or
    $passwordDialog[0].Values[1] -ne 'NOT Installed AND NOT WIX_UPGRADE_DETECTED AND UILevel = 5') {
    throw 'Password instructions must appear after a successful interactive fresh install only.'
}
$controls = @(Get-MsiRows 'SELECT `Dialog_`, `Control`, `Text` FROM `Control`')
if (-not @($controls | Where-Object { $_.Values[0] -eq 'GruxiPasswordDlg' -and $_.Values[1] -eq 'InstallPath' -and $_.Values[2].Contains('[INSTALLFOLDER]') }) -or
    -not @($controls | Where-Object { $_.Values[0] -eq 'GruxiPasswordDlg' -and $_.Values[2] -like '*--reset-admin-password*' })) {
    throw 'Password instructions must include the installation directory and password reset command.'
}
$events = @(Get-MsiRows 'SELECT `Dialog_`, `Control_`, `Event`, `Argument` FROM `ControlEvent`')
if (-not @($events | Where-Object {
    $_.Values[0] -eq 'GruxiPasswordDlg' -and $_.Values[1] -eq 'Next' -and
    $_.Values[2] -eq 'EndDialog' -and $_.Values[3] -eq 'Return'
})) {
    throw 'Password instructions must continue to the completion screen.'
}

Write-Host 'MSI service, firewall, and post-install UI checks passed.'
