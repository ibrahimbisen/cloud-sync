# Tries app.nsh: how the installer stops the running app and replaces its exe. With a made-up program under other names,
# in a folder of its own below %TEMP%; nothing of an installed Cloud Sync is touched. About 40 seconds.
param([string]$MakeNsis = "makensis", [string]$Pieces = (Join-Path $PSScriptRoot "..\app.nsh"))
$ErrorActionPreference = "Stop"
$base = Join-Path $env:TEMP "cloudsync-installer-test-$PID"
New-Item -ItemType Directory $base | Out-Null
$app = Join-Path $base "app.exe"
& "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe "/out:$app" (Join-Path $PSScriptRoot "App.cs")
if ($LASTEXITCODE) { throw "csc failed" }
$new = Join-Path $base "new.bin"; [IO.File]::WriteAllText($new, "the new version")
$newApp = Join-Path $base "newapp.exe"; [IO.File]::WriteAllBytes($newApp, [IO.File]::ReadAllBytes($app) + [byte[]](1, 2, 3))
$failed = @()
$cases = [ordered]@{}
function Check($ok, $what) { if ($ok) { "ok: $what" } else { "FAILED: $what"; $script:failed += $what } }
function Same($a, $b) { (Get-FileHash $a).Hash -eq (Get-FileHash $b).Hash }
function Start-Case($case, [switch]$Runs, [switch]$Deaf, $Exe = $newApp, $Prepare, $With = "/S") {
  $name = "CsiTest$PID$case"; $dir = Join-Path $base $case; $to = Join-Path $dir "app"
  New-Item -ItemType Directory $to | Out-Null
  Copy-Item $app "$to\$name.exe"
  if ($Deaf) { New-Item "$to\deaf.txt" | Out-Null }
  $c = @{ name = $name; to = $to; exe = "$to\$name.exe"; lock = $null }
  & $MakeNsis -V1 "-DNAME=$name" "-DOUT=$dir\setup.exe" "-DTO=$to" "-DEXE=$Exe" "-DPIECES=$Pieces" (Join-Path $PSScriptRoot "test.nsi") | Out-Host
  if ($LASTEXITCODE) { throw "makensis failed" }
  if ($Runs) { $c.first = Start-Process $c.exe -PassThru; while (-not (Test-Path "$to\started.txt")) { Start-Sleep -Milliseconds 50 } }
  if ($Prepare) { & $Prepare $c }
  $c.setup = Start-Process "$dir\setup.exe" $With -PassThru; $null = $c.setup.Handle
  $cases[$case] = $c
}
function Started($c) { (Get-Content "$($c.to)\started.txt" -Raw).Trim().Length }
try {
  Start-Case runs -Runs
  Start-Case deaf -Runs -Deaf
  Start-Case locked -Runs -Prepare { param($c) $c.lock = [IO.File]::Open($c.exe, "Open", "Read", "Read") }
  Start-Case nospace -Prepare { param($c) New-Item -ItemType Directory "$($c.exe).new" | Out-Null }
  Start-Case gone -With "/S", "/RELAUNCH" -Prepare { param($c) New-Item -ItemType Directory "$($c.exe).new" | Out-Null }
  Start-Case elsewhere -Prepare { param($c)
    $c.other = Join-Path $base "other place"; New-Item -ItemType Directory $c.other | Out-Null
    New-Item "HKCU:\Software\$($c.name)" | New-ItemProperty -Name DisplayIcon -Value "$($c.other)\$($c.name).exe" | Out-Null }
  foreach ($k in $cases.Keys) { if (-not $cases[$k].setup.WaitForExit(75000)) { Check $false "$k`: the installer ends" } }
  $c = $cases.runs
  Check ((Same $c.exe $newApp) -and (Test-Path "$($c.to)\entered.txt")) "the new version is there"
  Check (Test-Path "$($c.to)\saved.txt") "the running app could end by itself and write down what waited"
  $c = $cases.deaf
  Check ($c.first.HasExited -and (Same $c.exe $newApp)) "an app that does not answer is ended, and replaced"
  $c = $cases.locked
  Check (Same $c.exe $app) "locked: the old version is whole"
  Check (-not (Test-Path "$($c.to)\entered.txt") -and $c.setup.ExitCode -ne 0) "locked: it is not entered as installed (exit code $($c.setup.ExitCode))"
  Start-Sleep 1
  Check ((Started $c) -eq 2) "locked: the old version runs again"
  Check (-not (Test-Path "$($c.exe).new")) "locked: nothing is left"
  $c = $cases.nospace
  Check ((Same $c.exe $app) -and -not (Test-Path "$($c.to)\entered.txt")) "the new version can't be written: the old one stays"
  Check (-not (Test-Path "$($c.to)\started.txt")) "and is not started when it did not run"
  $c = $cases.gone
  Check ((Same $c.exe $app) -and (Test-Path "$($c.to)\started.txt")) "an update of the app that fails starts the old version again, also when it was gone already"
  $c = $cases.elsewhere
  Check ((Test-Path "$($c.other)\$($c.name).exe") -and (Same $c.exe $app)) "it is updated where it is installed"
} finally {
  foreach ($c in $cases.Values) {
    if ($c.lock) { $c.lock.Dispose() }
    Get-Process $c.name -ErrorAction SilentlyContinue | Stop-Process -Force
    Remove-Item "HKCU:\Software\$($c.name)" -ErrorAction SilentlyContinue
  }
  Start-Sleep 1
  Remove-Item -Recurse -Force $base
}
if ($failed) { "$($failed.Count) failed"; exit 1 }
"all passed"
