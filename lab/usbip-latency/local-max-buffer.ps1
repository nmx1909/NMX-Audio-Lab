# Run on a local Windows PC AFTER installing the original VB-CABLE driver,
# choosing the supported smallest Max Latency in the vendor panel, rebooting,
# and verifying the new Max Latency and 48 kHz internal sample rate in the panel.
# This script changes NO driver settings, installs nothing, and never reboots.
param(
 [Parameter(Mandatory=$true)][string]$Probe,
 [Parameter(Mandatory=$true)][ValidateRange(1,32768)][int]$VerifiedMaxSamples,
 [Parameter(Mandatory=$true)][string]$PanelEvidence,
 [string]$RenderName='CABLE Input (VB-Audio Virtual Cable)',
 [string]$CaptureName='CABLE Output (VB-Audio Virtual Cable)'
)
$ErrorActionPreference='Stop'
$probePath=(Resolve-Path $Probe).Path
$evidence=(Resolve-Path $PanelEvidence).Path
$dir=Join-Path $PWD ("vb-local-"+(Get-Date -Format yyyyMMdd-HHmmss))
New-Item $dir -ItemType Directory | Out-Null
Copy-Item $evidence (Join-Path $dir ('panel-before'+[IO.Path]::GetExtension($evidence)))
"User verified Max Latency: $VerifiedMaxSamples samples; evidence must be inspected. Run after reboot. Current Latency also inspect in panel." | Set-Content (Join-Path $dir 'settings.txt')
& $probePath list | Tee-Object -FilePath (Join-Path $dir 'endpoints.txt')
$failed=@()
foreach($mode in @('event10','eventmin','event20')){
 foreach($route in @('recording','render')){
  $argsList=@('compare-loopback','--render',$RenderName,'--profile',$mode)
  if($route -eq 'render'){$argsList+=@('--capture-render')}else{$argsList+=@('--capture',$CaptureName)}
  $log=Join-Path $dir "$route-$mode.txt"
  & $probePath @argsList 2>&1 | Tee-Object -FilePath $log
  if($LASTEXITCODE -ne 0){$failed+= "$route-$mode"}
 }
}
Write-Host "Results: $dir. Save panel screenshot after the tests in this folder."
if($failed.Count){throw ("Failed phases: "+($failed -join ', '))}
