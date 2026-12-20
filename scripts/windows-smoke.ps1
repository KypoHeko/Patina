# Only for a fresh GitHub-hosted Windows runner. Never exercise an existing profile.
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:PATINA_RUNNER -ne 'github-hosted' -or !$IsWindows) {
    throw 'This installer test requires a disposable GitHub-hosted Windows runner.'
}
$profileDir = Join-Path $env:APPDATA 'dev.patina.app'
if ((Test-Path -LiteralPath $profileDir) -or (Get-Process -Name patina -ErrorAction SilentlyContinue)) {
    throw 'Existing Patina profile or process detected'
}
$installers = @(Get-ChildItem src-tauri/target/release/bundle/nsis -Filter '*.exe' -File)
if ($installers.Count -ne 1) { throw 'Expected a single installer' }
$dir = Join-Path $env:RUNNER_TEMP ("Patina-" + [guid]::NewGuid().ToString('N'))
$exe = Join-Path $dir 'patina.exe'
function Invoke-PatinaSetup([string]$File, [string]$Options) {
    $job = Start-Process -FilePath $File -ArgumentList $Options -PassThru
    if (!$job.WaitForExit(180000) -or $job.ExitCode -ne 0) { throw "Setup failed or timed out ($File)" }
}
Invoke-PatinaSetup $installers[0].FullName "/S /D=$dir"
if (!(Test-Path -LiteralPath $exe)) { throw 'Installed binary missing' }
foreach ($mode in 'interrupt','reopen') {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $app = Start-Process -FilePath $exe -PassThru
    try {
        do {
            Start-Sleep -Milliseconds 250
            $app.Refresh()
            if ($app.HasExited) { throw "Patina exited early ($mode)" }
            if ($watch.Elapsed.TotalSeconds -gt 60) { throw 'Window startup timed out' }
        } until ($app.MainWindowHandle -ne 0 -and (Test-Path -LiteralPath (Join-Path $profileDir 'patina.db')))
        $elapsed = $watch.ElapsedMilliseconds
        Start-Sleep -Seconds 5
        $app.Refresh()
        if ($app.HasExited -or !$app.Responding) { throw 'Window unresponsive' }
        Write-Output "$mode window+db(ms)=$elapsed mainProcessWorkingSet(bytes)=$($app.WorkingSet64)"
        if ($mode -eq 'interrupt') { $app.Kill() }
        elseif (!$app.CloseMainWindow()) { throw 'Window rejected shutdown' }
        if (!$app.WaitForExit(15000)) { throw 'Shutdown timed out' }
    } finally {
        if (!$app.HasExited) { $app.Kill() }
        $app.Dispose()
    }
}
Invoke-PatinaSetup (Join-Path $dir 'uninstall.exe') '/S'
for ($i=0; $i -lt 30 -and (Test-Path -LiteralPath $exe); $i++) { Start-Sleep -Seconds 1 }
if (Test-Path -LiteralPath $exe) { throw 'Installed executable still present after uninstall' }
