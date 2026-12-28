# The installable Stambha runtime is separate from the ordinary Reims runtime.
$StambhaRequiredFiles = @(
    'bin/stambha-engine.exe'
    'firmware/edk2-code.fd'
    'firmware/edk2-vars.fd'
    'firmware/stambha.efi'
    'qemu/bin/qemu-img.exe'
    'qemu/bin/qemu-system-x86_64.exe'
    'qemu/bin/reims-vgpu-compile.exe'
    'qemu/share/vgabios-stdvga.bin'
    'NOTICE.md'
    'MSYS2-PACKAGES.txt'
    'licenses/stambha/NOTICE'
    'licenses/stambha/LICENSE'
    'licenses/stambha/LICENSES/GPL-3.0-or-later.txt'
    'licenses/edk2-licenses.txt'
)

$StambhaInstallerFile = 'bin/stela-dev.exe'
$StambhaInstallerCapability = 'stambha.hosted-install'

function Get-StambhaHash([string]$Path) {
    (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Assert-StambhaHash([string]$Path, [string]$Expected) {
    if ($Expected -cnotmatch '^[0-9a-f]{64}$') { throw "Missing or invalid SHA256 for $Path" }
    if ((Get-StambhaHash $Path) -cne $Expected) { throw "SHA256 mismatch for $Path" }
}

function Test-StambhaPayloadPath([string]$Path) {
    $Path -cin $StambhaRequiredFiles -or $Path -ceq $StambhaInstallerFile -or
    $Path -cmatch '^qemu/bin/[a-zA-Z0-9_.+-]+\.dll$' -or
    $Path -cmatch '^qemu/share/(bios(-256k)?\.bin|kvmvapic\.bin|vgabios\.bin|(efi|pxe)-virtio\.rom)$' -or
    $Path -ceq 'licenses/cargo/index.json' -or
    $Path -ceq 'licenses/msys2/libjpeg-turbo/simd/jsimdext.inc' -or
    $Path -match '^licenses/([A-Z0-9_+.-]+/)*([A-Z0-9_+.-]+\.(txt|md)|(LICEN[CS]E|COPYING|NOTICE|COPYRIGHT|README|AUTHORS)[A-Z0-9_.+-]*|[A-Z0-9-]+-[0-9]+\.[A-Z0-9_.+-]+|GPL|MIT|Linux-Syscall-Note)$'
}

function Write-StambhaText([string]$Path, [string]$Value) {
    [IO.File]::WriteAllText($Path, $Value.Replace("`r`n", "`n"), [Text.UTF8Encoding]::new($false))
}

function Invoke-StambhaCommand([string]$Executable, [string[]]$Arguments) {
    $output = & $Executable @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Executable $($Arguments -join ' ') failed ($LASTEXITCODE)" }
    $output
}

function Test-StambhaExecutables([string]$Payload) {
    $originalPath = $env:PATH
    try {
        $qemuBin = Join-Path $Payload 'qemu/bin'
        $env:PATH = "$qemuBin;$env:SystemRoot\System32;$env:SystemRoot"
        $engine = Join-Path $Payload 'bin/stambha-engine.exe'
        $info = (Invoke-StambhaCommand $engine @('info')) | ConvertFrom-Json
        if ($info.runtime_kind -cne 'stambha-hosted' -or $info.runtime_api -cne '0.1.0' -or
            $info.host_os -cne 'windows' -or $info.host_arch -cne 'x86_64' -or
            !$info.capabilities.qemu_uefi_boot_plan) { throw 'Unexpected Stambha boot-plan engine or API' }
        $selfTest = (Invoke-StambhaCommand $engine @('self-test')) | ConvertFrom-Json
        if ($selfTest.result -ne 42 -or $selfTest.guest_arch -cne 'arm64') {
            throw 'Stambha translated ARM64 self-test failed'
        }
        $installer = Join-Path $Payload $StambhaInstallerFile
        if (Test-Path -LiteralPath $installer -PathType Leaf) {
            $help = (Invoke-StambhaCommand $installer @('hosted-install', '--help')) -join "`n"
            if ($help -notmatch '--ipsw' -or $help -notmatch '--output') {
                throw 'Stela installer does not support file-backed ARM installation'
            }
        }
        $qemu = Join-Path $qemuBin 'qemu-system-x86_64.exe'
        $features = (Invoke-StambhaCommand $qemu @('-device', 'reims-graphics-pci,help')) -join "`n"
        if ($features -notmatch '(?m)^\s*x-hosted-arm64=') { throw 'QEMU lacks hosted ARM64 Reims graphics' }
        $accelerators = (Invoke-StambhaCommand $qemu @('-accel', 'help')) -join "`n"
        if ($accelerators -notmatch '(?m)^\s*whpx\s*$') { throw 'QEMU lacks WHPX' }
        [void](Invoke-StambhaCommand (Join-Path $qemuBin 'qemu-img.exe') @('--version'))
        (Invoke-StambhaCommand $qemu @('--version')) | Select-Object -First 1
    } finally {
        $env:PATH = $originalPath
    }
}
