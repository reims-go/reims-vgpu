# Only the verified historical tag can select the standalone wire-2 policy.
$Wire2Commit = 'd9c9bbb7e87844d1a1981440c10e453c6eda56a9'

function Get-CapabilitySet($Values, [string]$Source) {
    if ($Values -isnot [array] -or !$Values.Count) {
        throw "$Source needs an explicit nonempty capabilities array"
    }
    $set = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($value in $Values) {
        if ($value -isnot [string] -or $value -cnotmatch '\A[a-z0-9]+(?:-[a-z0-9]+)*\z') {
            throw "Invalid capability in $Source"
        }
        if (!$set.Add($value)) { throw "Duplicate capability in $Source ($value)" }
    }
    return ,$set
}

function Assert-RuntimeCapabilities($Manifest, $Features, [string]$RuntimeCommit) {
    if ($RuntimeCommit -and $Manifest.full_commit -cne $RuntimeCommit) {
        throw "Unexpected runtime commit $($Manifest.full_commit), expected $RuntimeCommit"
    }
    $actual = Get-CapabilitySet $Manifest.capabilities 'manifest.json'
    $expected = Get-CapabilitySet $Features.capabilities 'reims-go-runtime.json'
    if (!$actual.SetEquals($expected)) {
        throw "Runtime capabilities differ from source. Expected [$($expected -join ', ')], got [$($actual -join ', ')]"
    }
    if ($RuntimeCommit -ceq $Wire2Commit) {
        if (!$actual.Contains('vm-suspend') -or $actual.Contains('bundled-wire2-rollback-v1') -or $Features.wire2_component) {
            throw 'Invalid standalone wire-2 capabilities'
        }
        return
    }
    foreach ($removed in 'vm-suspend', 'win32-native-aio') {
        if ($actual.Contains($removed)) { throw "Unsupported mainline capability ($removed)" }
    }
    $pin = $Features.wire2_component
    if ($actual.Contains('bundled-wire2-rollback-v1') -ne [bool]$pin) {
        throw 'The compatibility profile does not match the source revision'
    }
    if ($pin) {
        if ($pin.full_commit -cne $Wire2Commit -or $Manifest.compatibility.wire2.full_commit -cne $pin.full_commit) {
            throw 'The bundled compatibility source commit does not match its pin'
        }
        foreach ($key in 'manifest','runtime','source','msys2_source') {
            if ($pin.sha256.$key -cnotmatch '^[0-9a-f]{64}$' -or
                $pin.sha256.$key -cne $Manifest.compatibility.wire2.sha256.$key) {
                throw "Incorrect bundled wire-2 pin ($key)"
            }
        }
    }
}

function Assert-RuntimeDevices([string]$HelpText, [bool]$Mainline) {
    $devices = @('reims-graphics-pci')
    if ($Mainline) { $devices += 'usb-redir', 'usb-host' }
    foreach ($device in $devices) {
        if ($HelpText -cnotmatch ('(?m)^\s*name "' + [regex]::Escape($device) + '"')) {
            throw "qemu -device help does not list $device"
        }
    }
}
