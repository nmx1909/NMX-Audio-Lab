# Use after a normal vendor installation on a local Windows PC.
# The operator changes settings and reboots. This script records the evidence.
param(
    [Parameter(Mandatory)][ValidateSet('Before','Measure','Post')][string]$Phase,
    [Parameter(Mandatory)][string]$Out,
    [Parameter(Mandatory)][string]$PanelEvidence,
    [Parameter(Mandatory)][ValidateRange(1,32768)][int]$MaxSamples,
    [Parameter(Mandatory)][ValidateRange(1,32768)][int]$CurrentSamples,
    [Parameter(Mandatory)][ValidateRange(8000,192000)][int]$InternalRate,
    [string]$Probe,
    [ValidateRange(1,10000)][int]$Markers = 120,
    [ValidateRange(40,30000)][int]$IntervalMs = 250,
    [switch]$TraceCpu
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
if (!$IsWindows) { throw 'Use PowerShell 7 on the Windows test machine.' }

$Out = (New-Item $Out -ItemType Directory -Force).FullName
$file = Join-Path $Out "$Phase.json"
if (Test-Path -LiteralPath $file) { throw "Evidence already exists: $file" }
$os = Get-CimInstance Win32_OperatingSystem
$bootTicks = [string]$os.LastBootUpTime.ToUniversalTime().Ticks
if ($Phase -ne 'Before') {
    $before = Get-Content -Raw -LiteralPath (Join-Path $Out 'Before.json') | ConvertFrom-Json
    if ($before.computer -ne $env:COMPUTERNAME -or $before.bootTicks -eq $bootTicks) {
        throw 'Evidence must come from the same machine after a reboot.'
    }
}
if ($Phase -eq 'Post') {
    $during = Get-Content -Raw -LiteralPath (Join-Path $Out 'Measure.json') | ConvertFrom-Json
    if ($during.bootTicks -ne $bootTicks) { throw 'Collect post-test evidence on the measurement boot.' }
}
if ($Phase -eq 'Measure') {
    if (!$Probe) { throw 'The native Windows probe is required for Measure.' }
    if ($InternalRate -ne 48000) { throw 'Use a panel-verified internal 48 kHz rate for the 48 kHz matrix.' }
    $Probe = (Resolve-Path -LiteralPath $Probe).Path
}
$panel = (Get-Item -LiteralPath $PanelEvidence).FullName
$copy = Join-Path $Out ($Phase + [IO.Path]::GetExtension($panel))
Copy-Item -LiteralPath $panel -Destination $copy
$drivers = Get-CimInstance Win32_PnPSignedDriver | Where-Object {
    $_.DeviceName -match 'VB-Audio|VB-CABLE' -or $_.DeviceClass -eq 'MEDIA'
} | Select-Object DeviceId, DeviceName, DriverVersion, InfName, IsSigned, Signer
[ordered]@{
    utc = [DateTime]::UtcNow.ToString('o')
    computer = $env:COMPUTERNAME
    bootTicks = $bootTicks
    windowsBuild = $os.BuildNumber
    operatorMaxSamples = $MaxSamples
    operatorCurrentSamples = $CurrentSamples
    operatorInternalRate = $InternalRate
    panelFile = [IO.Path]::GetFileName($copy)
    panelSha256 = (Get-FileHash -LiteralPath $copy -Algorithm SHA256).Hash
    driverInventory = @($drivers)
} | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $file

if ($Phase -eq 'Post' -and ($during.operatorMaxSamples -ne $MaxSamples -or
        $during.operatorCurrentSamples -ne $CurrentSamples -or $during.operatorInternalRate -ne $InternalRate)) {
    throw 'The post-test settings differ from the measurement settings. Both records have been preserved.'
}
if ($Phase -ne 'Measure') { return }


(Get-FileHash -LiteralPath $Probe -Algorithm SHA256).Hash | Set-Content (Join-Path $Out 'probe-sha256.txt')
$traceStarted = $false
$results = [Collections.Generic.List[object]]::new()
try {
    if ($TraceCpu) {
        & wpr.exe -start CPU -filemode
        if ($LASTEXITCODE -ne 0) { throw 'WPR did not start.' }
        $traceStarted = $true
    }
    $routes = @('full','endpoint-loopback','process-loopback')
    foreach ($profile in @('polling','eventmin','event10','event20')) {
        foreach ($route in $routes) {
            $name = "$profile-$route"
            $target = Join-Path $Out $name
            $policy = if ($profile -eq 'eventmin') { 'adaptive' } else { 'matched' }
            & $Probe benchmark --provider vb --route $route --profile $profile --queue-policy $policy `
                --markers $Markers --interval-ms $IntervalMs --out $target 2>&1 |
                Tee-Object -FilePath (Join-Path $Out "$name.log")
            $results.Add([pscustomobject]@{ trial = $name; exit = $LASTEXITCODE })
        }
        [array]::Reverse($routes)
    }
} finally {
    if ($traceStarted) {
        & wpr.exe -stop (Join-Path $Out 'cpu.etl')
        $LASTEXITCODE | Set-Content -LiteralPath (Join-Path $Out 'wpr-stop-exit.txt')
    }
    if ($results.Count) { $results | Export-Csv (Join-Path $Out 'trials.csv') -NoTypeInformation }
}
if (@($results | Where-Object exit -ne 0).Count) { throw 'One or more trials failed. Record Post evidence and inspect trials.csv.' }
