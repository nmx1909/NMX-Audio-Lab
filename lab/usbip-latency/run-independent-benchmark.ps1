param(
    [Parameter(Mandatory)][string]$Probe,
    [Parameter(Mandatory)][string]$Out,
    [ValidateSet('quick','sweep')][string]$Mode = 'quick',
    [ValidateRange(1,2147483647)][int]$Seed = 42,
    [ValidateRange(1,10000)][int]$Markers = 16,
    [ValidateRange(40,30000)][int]$IntervalMs = 250,
    [ValidateRange(2,20)][int]$Rounds = 2,
    [ValidateRange(0,32)][int]$LoadWorkers = 0,
    [switch]$TraceCpu,
    [switch]$SavePcm,
    [switch]$VbLiveSweep
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$Probe = (Resolve-Path -LiteralPath $Probe).Path
$Out = (New-Item $Out -ItemType Directory -Force).FullName
$installation = Join-Path $Out 'driver-installation.json'
$drivers = if (Test-Path -LiteralPath $installation) {
    Get-Content -Raw -LiteralPath $installation | ConvertFrom-Json
} else { $null }
$os = Get-CimInstance Win32_OperatingSystem
$services = @(Get-CimInstance Win32_Service -Filter "Name='Audiosrv' OR Name='AudioEndpointBuilder'")
$serviceIds = @($services | Where-Object ProcessId -gt 0 | ForEach-Object ProcessId)
$inventory = Get-CimInstance Win32_PnPSignedDriver | Where-Object {
    $_.DeviceClass -in @('MEDIA','AudioEndpoint') -or $_.DeviceName -match 'USB.?IP|VB-Audio|VB-CABLE'
} | Select-Object DeviceId, DeviceName, DriverVersion, InfName, IsSigned, Signer
[ordered]@{
    windowsBuild = $os.BuildNumber
    lastBootUtc = $os.LastBootUpTime.ToUniversalTime().ToString('o')
    logicalCpus = [Environment]::ProcessorCount
    seed = $Seed
    rounds = $Rounds
    markersPerChannel = $Markers
    intervalMs = $IntervalMs
    loadWorkers = $LoadWorkers
    traceCpu = [bool]$TraceCpu
    probeSha256 = (Get-FileHash -LiteralPath $Probe -Algorithm SHA256).Hash
    services = @($services | Select-Object Name, ProcessId, State)
    driverInventory = @($inventory)
} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $Out 'machine.json')
$endpoints = & $Probe list 2>&1 | Out-String
$endpoints | Set-Content -LiteralPath (Join-Path $Out 'endpoints-before.txt')

$rows = [Collections.Generic.List[object]]::new()
$jobs = [Collections.Generic.List[object]]::new()
$random = [Random]::new($Seed)
$millis = $Markers * $IntervalMs + 16000
$freq = [Diagnostics.Stopwatch]::Frequency

function Get-CpuSnapshot($ProgramId) {
    $qpc = [long][Math]::Floor([decimal]([Diagnostics.Stopwatch]::GetTimestamp()) * 10000000 / $freq)
    $ids = @($serviceIds) + @($ProgramId)
    $processes = @(Get-Process -Name audiodg -ErrorAction SilentlyContinue)
    $ids = @($ids | Where-Object { $_ -gt 0 })
    if ($ids.Count) { $processes += @(Get-Process -Id $ids -ErrorAction SilentlyContinue) }
    foreach ($process in ($processes | Sort-Object Id -Unique)) {
        try {
            [pscustomobject]@{
                qpc_100ns = $qpc
                pid = $process.Id
                role = if ($process.Id -eq $ProgramId) { 'probe' } elseif ($process.Id -in $serviceIds) { 'audio-service-host' } else { 'audiodg' }
                total_cpu_seconds = $process.TotalProcessorTime.TotalSeconds
                kernel_cpu_seconds = $process.PrivilegedProcessorTime.TotalSeconds
                user_cpu_seconds = $process.UserProcessorTime.TotalSeconds
                working_set_bytes = $process.WorkingSet64
            }
        } catch { Write-Verbose "Process $($process.Id) no longer readable: $_" }
    }
}

function Invoke-Trial($Name, $Provider, $Route, $Profile, $Policy, $SignalSeed, $QueueFrames = 0, $Pair = '', $Exclude = $false) {
    $folder = (New-Item (Join-Path $Out $Name) -ItemType Directory).FullName
    $details = [ordered]@{
        trial = $Name; provider = $Provider; route = $Route; profile = $Profile; policy = $Policy
        signal_seed = $SignalSeed; paired_trial = $Pair; status = 'not-run'; exit = $null; detail = ''
        qpc_begin = $null; qpc_end = $null
        consumer = ''; quality = ''; comparability = ''; queue = ''; capture_clock = ''
        active_render = ''; active_capture = ''; isolation = ''
        etw = if ($TraceCpu) { 'pending' } else { 'disabled' }
        vb_driver = if ($Provider -ne 'vb') { 'n/a' } elseif ($drivers) { 'hosted-unrebooted' } else { 'operator-evidence-required' }
    }
    $traceStarted = $false
    $process = $null
    $resources = [Collections.Generic.List[object]]::new()
    $machineCpu = [Collections.Generic.List[object]]::new()
    $elapsed = [Diagnostics.Stopwatch]::StartNew()
    try {
        if ($drivers -and $Provider -in @('vb','usb') -and !$drivers.$Provider.installed) {
            $details.status = 'unavailable'
            $details.detail = $drivers.$Provider.detail
            return
        }
        if ($TraceCpu) {
            & wpr.exe -start CPU -filemode 2>&1 | Set-Content -LiteralPath (Join-Path $folder 'wpr-start.txt')
            $traceStarted = $LASTEXITCODE -eq 0
            $details.etw = if ($traceStarted) { 'recording' } else { 'start-failed' }
        }
        $info = [Diagnostics.ProcessStartInfo]::new($Probe)
        $info.UseShellExecute = $false
        $info.RedirectStandardOutput = $true
        $info.RedirectStandardError = $true
        $arguments = @('benchmark','--provider',$Provider,'--route',$Route,'--profile',$Profile,
            '--queue-policy',$Policy,'--out',$folder,'--seed',"$SignalSeed",'--markers',"$Markers",'--interval-ms',"$IntervalMs")
        if ($QueueFrames -gt 0) { $arguments += @('--queue-frames',"$QueueFrames") }
        if ($Exclude) { $arguments += '--check-exclusion' }
        elseif ($SavePcm) { $arguments += '--save-pcm' }
        foreach ($arg in $arguments) { $info.ArgumentList.Add($arg) }
        $process = [Diagnostics.Process]::Start($info)
        $stdOut = $process.StandardOutput.ReadToEndAsync()
        $stdErr = $process.StandardError.ReadToEndAsync()
        $lastMachine = -2000
        while (!$process.HasExited -and $elapsed.ElapsedMilliseconds -lt ($millis + 75000)) {
            foreach ($snapshot in @(Get-CpuSnapshot $process.Id)) { $resources.Add($snapshot) }
            if ($elapsed.ElapsedMilliseconds - $lastMachine -ge 2000) {
                try {
                    $counter = Get-CimInstance Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'"
                    if ($counter) {
                        $machineCpu.Add([pscustomobject]@{
                            qpc_100ns = [long][Math]::Floor([decimal]([Diagnostics.Stopwatch]::GetTimestamp()) * 10000000 / $freq)
                            cpu_percent = $counter.PercentProcessorTime
                            privileged_percent = $counter.PercentPrivilegedTime
                            dpc_percent = $counter.PercentDPCTime
                            interrupt_percent = $counter.PercentInterruptTime
                        })
                    }
                } catch { Write-Verbose "Machine performance counter unavailable: $_" }
                $lastMachine = $elapsed.ElapsedMilliseconds
            }
            Start-Sleep -Milliseconds 500
        }
        if (!$process.HasExited) { $process.Kill($true); $details.status = 'timeout' }
        $process.WaitForExit()
        $details.exit = $process.ExitCode
        $stdoutText = $stdOut.GetAwaiter().GetResult()
        $stderrText = $stdErr.GetAwaiter().GetResult()
        $stdoutText | Set-Content -LiteralPath (Join-Path $folder 'stdout.txt')
        $stderrText | Set-Content -LiteralPath (Join-Path $folder 'stderr.txt')
        foreach ($line in ($stdoutText -split '\r?\n')) {
            switch -Regex ($line) {
                '^MEASUREMENT_BEGIN qpc_100ns=(\d+)' { $details.qpc_begin = $Matches[1] }
                '^MEASUREMENT_END qpc_100ns=(\d+)' { $details.qpc_end = $Matches[1] }
                '^QUALITY ' { $details.quality = $line }
                '^LATENCY kind=consumer ' { $details.consumer = $line }
                '^COMPARABILITY ' { $details.comparability = $line }
                '^QUEUE ' { $details.queue = $line }
                '^CAPTURE_CLOCK ' { $details.capture_clock = $line }
                '^ISOLATION_CONTROL ' { $details.isolation = $line }
                '^ACTIVE_PERIOD direction=render (.*)$' { $details.active_render = $Matches[1] }
                '^ACTIVE_PERIOD direction=capture (.*)$' { $details.active_capture = $Matches[1] }
            }
        }
        if ($details.status -ne 'timeout') {
            $details.status = if ($details.exit -eq 0) { 'passed' }
                elseif ($stderrText -match 'capture setup:[^\r\n]*0x80070005') { 'capture-access-denied' }
                elseif ($stderrText -match 'profile unavailable|0x8889002[89]') { 'unsupported-profile' }
                elseif ($details.quality) { 'quality-failure' }
                else { 'setup-failure' }
        }
        $details.detail = $stderrText.Trim()
    } catch {
        $details.status = 'infrastructure-failure'
        $details.detail = "$_"
    } finally {
        if ($process -and !$process.HasExited) { $process.Kill($true); $process.WaitForExit() }
        if ($traceStarted) {
            & wpr.exe -stop (Join-Path $folder 'cpu.etl') 2>&1 | Set-Content -LiteralPath (Join-Path $folder 'wpr-stop.txt')
            $details.etw = if ($LASTEXITCODE -eq 0) { 'recorded' } else { 'stop-failed' }
        }
        if ($resources.Count) { $resources | Export-Csv (Join-Path $folder 'process-cpu.csv') -NoTypeInformation }
        if ($machineCpu.Count) { $machineCpu | Export-Csv (Join-Path $folder 'machine-cpu.csv') -NoTypeInformation }
        $details | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $folder 'result.json')
        $rows.Add([pscustomobject]$details)
        $headline = ("$($details.status) $($details.detail) $($details.queue) $($details.consumer) $($details.quality)" -replace '[\r\n]+',' ').Trim().Replace('%','%25')
        if ($env:GITHUB_ACTIONS -eq 'true') { Write-Host "::notice title=${Name}::$headline" } else { Write-Host "$Name $headline" }
    }
}

try {
    for ($i = 0; $i -lt $LoadWorkers; $i++) {
        $jobs.Add((Start-Job -ScriptBlock { while ($true) { for ($j=1; $j -le 16384; $j++) { [void][Math]::Sqrt($j) } } }))
    }
    if ($jobs.Count) { Start-Sleep -Seconds 3 }
    $idle = @(for ($i = 0; $i -lt 4; $i++) {
        Get-CpuSnapshot 0
        Start-Sleep -Milliseconds 500
    })
    if ($idle.Count) { $idle | Export-Csv (Join-Path $Out 'pretrial-audio-cpu.csv') -NoTypeInformation }
    $profiles = @(
        @{ name = 'polling'; profile = 'polling'; policy = 'matched'; queue = 0 },
        @{ name = 'eventmin'; profile = 'eventmin'; policy = 'adaptive'; queue = 0 }
    )
    if ($Mode -eq 'sweep') {
        $profiles += @(
            @{ name = 'event10'; profile = 'event10'; policy = 'matched'; queue = 0 },
            @{ name = 'event20'; profile = 'event20'; policy = 'matched'; queue = 0 },
            @{ name = 'eventmin-q240'; profile = 'eventmin'; policy = 'adaptive'; queue = 240 },
            @{ name = 'eventmin-q960'; profile = 'eventmin'; policy = 'adaptive'; queue = 960 }
        )
    }
    foreach ($setting in $profiles) {
        $providers = @('vb','usb')
        if ($random.Next(2)) { [array]::Reverse($providers) }
        for ($round = 1; $round -le $Rounds; $round++) {
            $signalSeed = $random.Next()
            $pairName = "full-$($setting.name)-r$round"
            foreach ($provider in $providers) {
                Invoke-Trial "$pairName-$provider" $provider 'full' $setting.profile $setting.policy $signalSeed $setting.queue $pairName
            }
            [array]::Reverse($providers)
        }
    }

    # Use one render endpoint for the two WASAPI taps whenever possible.
    # USB direct uses the USB endpoint and is evaluated only in the tap group.
    $tapProvider = if ($endpoints -match '(?m)^render: .*CABLE Input \(VB-Audio Virtual Cable\)') { 'vb' }
        elseif ($endpoints -match '(?m)^render: ') { 'system' }
        elseif ($drivers -and $drivers.usb.installed) { 'usb' }
        else { 'system' }
    $taps = @('process-loopback','endpoint-loopback','usb-direct')
    if ($random.Next(2)) { [array]::Reverse($taps) }
    for ($round = 1; $round -le $Rounds; $round++) {
        $signalSeed = $random.Next()
        foreach ($route in $taps) {
            $provider = if ($route -eq 'usb-direct') { 'usb' } else { $tapProvider }
            Invoke-Trial "tap-r$round-$route" $provider $route 'polling' 'matched' $signalSeed
        }
        [array]::Reverse($taps)
    }
    Invoke-Trial 'tap-min-endpoint-loopback' $tapProvider 'endpoint-loopback' 'eventmin' 'adaptive' ($random.Next())
    Invoke-Trial 'tap-min-usb-direct' 'usb' 'usb-direct' 'eventmin' 'adaptive' ($random.Next())
    Invoke-Trial 'control-process-exclusion' $tapProvider 'process-loopback' 'polling' 'matched' ($random.Next()) 0 '' $true

    if ($VbLiveSweep) {
        $evidence = (New-Item (Join-Path $Out 'vb-panel-evidence') -ItemType Directory).FullName
        $panel = $null
        try {
            if (!$drivers -or !$drivers.vb.installed -or !$drivers.vb.panel) {
                throw 'No verified vendor panel from the hosted installation'
            }
            . (Join-Path $PSScriptRoot 'vb-live-latency.ps1')
            $panel = Open-VbPanel $drivers.vb.panel
            $values = @(7168, 1536, 768, 384) | Sort-Object { $random.Next() }
            foreach ($samples in $values) {
                $label = "requested-current-$samples"
                try {
                    Set-VbLiveLatency $panel $samples $label $evidence
                    Invoke-Trial "vb-$label" 'vb' 'full' 'eventmin' 'adaptive' ($random.Next())
                    Save-VbPanel $panel (Join-Path $evidence "$label-posttest.png")
                } catch {
                    "$label unavailable: $_" | Add-Content -LiteralPath (Join-Path $evidence 'panel-status.txt')
                }
            }
        } catch {
            "Sweep unavailable: $_" | Add-Content -LiteralPath (Join-Path $evidence 'panel-status.txt')
        } finally {
            if ($panel -and !$panel.HasExited) { Stop-Process -Id $panel.Id -ErrorAction SilentlyContinue }
        }
        'Current values are requests until panel images are verified. No change to Max Latency was attempted.' |
            Add-Content -LiteralPath (Join-Path $evidence 'panel-status.txt')
    }

} finally {
    foreach ($job in $jobs) {
        Stop-Job $job -ErrorAction SilentlyContinue
        Remove-Job $job -Force -ErrorAction SilentlyContinue
    }
    if ($rows.Count) { $rows | Export-Csv (Join-Path $Out 'trials.csv') -NoTypeInformation }
    $pairings = $rows | Where-Object paired_trial | Group-Object paired_trial | ForEach-Object {
        $vb = $_.Group | Where-Object provider -eq 'vb'
        $usb = $_.Group | Where-Object provider -eq 'usb'
        $reason = if (!$vb -or !$usb -or $vb.status -ne 'passed' -or $usb.status -ne 'passed') { 'incomplete-or-failed' }
            elseif ($vb.policy -eq 'adaptive') { 'tuned-separate-criteria' }
            elseif (!$vb.active_render -or !$vb.active_capture -or $vb.active_render -match 'unavailable' -or $vb.active_capture -match 'unavailable') { 'unverified-engine' }
            elseif ($vb.active_render -ne $usb.active_render -or $vb.active_capture -ne $usb.active_capture) { 'different-engine-or-format' }
            elseif (($vb.queue -replace ' capacity=.*','') -ne ($usb.queue -replace ' capacity=.*','')) { 'different-effective-queue' }
            else { 'matched' }
        [pscustomobject]@{
            pair = $_.Name; classification = $reason; vb_status = $vb.status; usb_status = $usb.status
            vb_render = $vb.active_render; usb_render = $usb.active_render
            vb_capture = $vb.active_capture; usb_capture = $usb.active_capture
            vb_queue = $vb.queue; usb_queue = $usb.queue
        }
    }
    if ($pairings) { $pairings | Export-Csv (Join-Path $Out 'pairs.csv') -NoTypeInformation }
    if ($env:GITHUB_STEP_SUMMARY -and $rows.Count) {
        $summary = @('### Independent Windows audio benchmark', '', '| Trial | Outcome |', '|---|---|')
        foreach ($row in $rows) { $summary += "| $($row.trial) | $($row.status) |" }
        $summary | Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY
    }
}
$required = @($rows | Where-Object { $_.profile -eq 'polling' })
if (!$required.Count -or @($required | Where-Object status -ne 'passed').Count) {
    throw 'At least one required polling trial failed or was unavailable. Inspect trials.csv and per-trial artifacts.'
}
if (@($rows | Where-Object { $_.status -notin @('passed','unsupported-profile') -or ($TraceCpu -and $_.etw -ne 'recorded') }).Count) {
    throw 'At least one trial failed. Inspect trials.csv and per-trial artifacts.'
}
