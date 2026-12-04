# Use only on the disposable hosted Windows runner. Local labs install via vendor instructions.
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
$Out = (New-Item $Out -ItemType Directory -Force).FullName
$downloads = (New-Item (Join-Path $env:RUNNER_TEMP 'nmx-audio-lab-drivers') -ItemType Directory -Force).FullName

function Get-VerifiedDownload($Url, $Name, $Sha256) {
    $file = Join-Path $downloads $Name
    Invoke-WebRequest -Uri $Url -OutFile $file
    if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $Sha256) {
        throw "$Name differs from the reviewed package"
    }
    return $file
}

function Confirm-Signature($File) {
    $signature = Get-AuthenticodeSignature -LiteralPath $File
    Write-Host "Signature $(Split-Path $File -Leaf): $($signature.Status) $($signature.SignerCertificate.Subject)"
    if ($signature.Status -ne 'Valid') { throw "Invalid Authenticode signature: $File" }
}

function Invoke-VerifiedInstaller($File, $Arguments) {
    $program = Start-Process -FilePath $File -WorkingDirectory (Split-Path $File) -ArgumentList $Arguments -PassThru
    if (!$program.WaitForExit(90000)) {
        Stop-Process -Id $program.Id -ErrorAction SilentlyContinue
        throw 'Installer did not complete within 90 seconds'
    }
    return $program.ExitCode
}

$state = [ordered]@{
    usb = [ordered]@{ installed = $false; restarted = $false; detail = '' }
    vb = [ordered]@{ installed = $false; restarted = $false; detail = ''; panel = '' }
}
try {
    $usb = Get-VerifiedDownload 'https://github.com/vadimgrn/usbip-win2/releases/download/v.0.9.8.1/USBip-0.9.8.1-x64.exe' 'USBip-0.9.8.1-x64.exe' '38cad6d4432b52d5bb9409d9ad03b72fdffc4ada4cd3a48fbeca1a2752a8518a'
    Confirm-Signature $usb
    $code = Invoke-VerifiedInstaller $usb @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', '/COMPONENTS=main,client')
    if ($code -ne 0) { throw "USB/IP installer exited $code" }
    $state.usb.installed = $true
    $state.usb.detail = "USB/IP 0.9.8.1 installer exit $code"
} catch {
    $state.usb.detail = "$_"
    Write-Warning "USB/IP setup: $_"
}
try {
    $zip = Get-VerifiedDownload 'https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip' 'VBCABLE_Driver_Pack46.zip' 'bc44e8974191a5a2427d6c979e2dab08dbb09925f3f435dfa2f0ba3e45b6eb90'
    $vb = Join-Path $downloads 'vb-original'
    Expand-Archive -LiteralPath $zip -DestinationPath $vb
    $setup = Join-Path $vb 'VBCABLE_Setup_x64.exe'
    Confirm-Signature $setup
    Confirm-Signature (Join-Path $vb 'vbaudio_cable64_win10.cat')
    $code = Invoke-VerifiedInstaller $setup @('-i', '-h')
    if ($code -notin @(0,3010)) { throw "VB-CABLE installer exited $code" }
    $state.vb.installed = $true
    $state.vb.panel = Join-Path $vb 'VBCABLE_ControlPanel.exe'
    $state.vb.detail = "VB-CABLE Pack 46 installer exit $code. Vendor-required reboot has not been performed."
} catch {
    $state.vb.detail = "$_"
    Write-Warning "VB-CABLE setup: $_"
}
foreach ($name in @('AudioEndpointBuilder', 'Audiosrv')) {
    try {
        $service = Get-Service -Name $name
        if ($service.Status -ne 'Running') { Start-Service -Name $name }
    } catch { Write-Warning "Unable to start ${name}: $_" }
}
$state | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $Out 'driver-installation.json')
