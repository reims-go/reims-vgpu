$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'runtime-capabilities.ps1')

function Assert-Rejected([scriptblock]$Action, [string]$Message) {
    try { & $Action } catch {
        if ($_.Exception.Message -notlike $Message) { throw }
        return
    }
    throw "Expected rejection matching $Message"
}

$tip = '1' * 40
$capabilities = @(
    'bundled-wire2-rollback-v1', 'client-window-close', 'display-fixed-mode',
    'nested-virt-nonfatal', 'win10-compat', 'win10-startup-ipis', 'win32-coroutine-fiber',
    'win32-unicode-input', 'window-file-drop', 'window-release-shortcut', 'window-text-drop'
)
$hashes = @{ manifest = '1' * 64; runtime = '2' * 64; source = '3' * 64; msys2_source = '4' * 64 }
$features = @{
    capabilities = $capabilities
    wire2_component = @{ full_commit = $Wire2Commit; sha256 = $hashes }
}
$manifest = @{
    full_commit = $tip
    capabilities = @($capabilities | Sort-Object -Descending)
    compatibility = @{ wire2 = @{ full_commit = $Wire2Commit; sha256 = $hashes.Clone() } }
}
Assert-RuntimeCapabilities $manifest $features $tip
foreach ($key in $hashes.Keys) {
    $manifest.compatibility.wire2.sha256[$key] = '0' * 64
    Assert-Rejected { Assert-RuntimeCapabilities $manifest $features $tip } '*wire-2 pin*'
    $manifest.compatibility.wire2.sha256[$key] = $hashes[$key]
}
foreach ($removed in 'vm-suspend', 'win32-native-aio') {
    $manifest.capabilities = $capabilities + $removed
    Assert-Rejected { Assert-RuntimeCapabilities $manifest $features $tip } '*differ from source*'
    $features.capabilities = $manifest.capabilities
    Assert-Rejected { Assert-RuntimeCapabilities $manifest $features $tip } '*Unsupported mainline*'
    $features.capabilities = $capabilities
}
$manifest.capabilities = $capabilities[1..10]
Assert-Rejected { Assert-RuntimeCapabilities $manifest $features $tip } '*differ from source*'
$manifest.capabilities = $capabilities + $capabilities[0]
Assert-Rejected { Assert-RuntimeCapabilities $manifest $features $tip } '*Duplicate*'
$manifest.capabilities = 'vm-suspend'
Assert-Rejected { Assert-RuntimeCapabilities $manifest $features $tip } '*array*'
$manifest.capabilities = @()
Assert-Rejected { Assert-RuntimeCapabilities $manifest $features $tip } '*array*'
$manifest.capabilities = @('Client-Window-Close')
Assert-Rejected { Assert-RuntimeCapabilities $manifest $features $tip } '*Invalid capability*'

$legacy = @{ full_commit = $Wire2Commit; capabilities = @('client-window-close','vm-suspend') }
Assert-RuntimeCapabilities $legacy $legacy $Wire2Commit
Assert-Rejected { Assert-RuntimeCapabilities $legacy $legacy $tip } '*Unexpected runtime commit*'
Assert-Rejected { Assert-RuntimeCapabilities $legacy $legacy '' } '*Unsupported mainline*'
$legacy.capabilities = @('client-window-close')
Assert-Rejected { Assert-RuntimeCapabilities $legacy $legacy $Wire2Commit } '*standalone wire-2*'

$graphics = 'name "reims-graphics-pci", bus PCI'
$usb = @('name "usb-redir", bus USB', 'name "usb-host", bus USB')
Assert-RuntimeDevices $graphics $false
Assert-RuntimeDevices ((@($graphics) + $usb) -join [Environment]::NewLine) $true
foreach ($partial in $usb) {
    Assert-Rejected { Assert-RuntimeDevices ((@($graphics, $partial)) -join [Environment]::NewLine) $true } '*does not list usb-*'
}
Write-Host 'PASS Mainline capabilities, standalone and bundled wire-2 profiles, and QEMU devices'
