$ErrorActionPreference = 'Continue'
$script:bad = 0
function Left($what) {
  $a = @{}; Get-Process | ForEach-Object { $a[$_.Id] = $_.TotalProcessorTime.TotalSeconds }
  Start-Sleep 5
  $total = 0; $spin = 0
  foreach ($p in Get-Process) {
    $used = $p.TotalProcessorTime.TotalSeconds - [double]$a[$p.Id]; $total += $used
    if ($p.Name -match 'conhost' -and $used -gt 0.5) { $spin++ ; Write-Host ("  conhost {0} cpu/5s={1:n2}" -f $p.Id, $used) }
  }
  Write-Host ("LEFT after {0}: conhost={1} spinning={2} cpu={3:n1}s/5s on {4} cores" -f $what, @(Get-Process conhost -ErrorAction SilentlyContinue).Count, $spin, $total, $env:NUMBER_OF_PROCESSORS)
  return $spin
}
function Run($what, [bool]$wantPass, [string[]]$with) {
  Write-Host "##### $what"
  $t = Get-Date
  $out = & cargo test @with 2>&1 | ForEach-Object { "$_" }
  $ok = $LASTEXITCODE -eq 0
  $out | Select-String 'real_pty|console_host|test result: F|panicked|FAILED|still there|as \(ms|^error' | ForEach-Object { $s = "$_"; Write-Host $s.Substring(0, [Math]::Min(300, $s.Length)) }
  Write-Host ("RESULT {0}: pass={1} wanted={2} took {3:n1}s" -f $what, $ok, $wantPass, ((Get-Date) - $t).TotalSeconds)
  $spin = Left $what
  if ($ok -ne $wantPass -or ($wantPass -and $spin -gt 0)) { $script:bad++ }
}
$null = Left 'nothing'
Run 'whole workspace' $true @('--workspace','--no-fail-fast')
1..8 | ForEach-Object { Run "terminal $_" $true @('-p','saint-terminal','--lib') }
Run 'archive in the server' $true @('-p','saint-server','--lib','--','thread_lifecycle')
Run 'terminal after that' $true @('-p','saint-terminal','--lib')
# Without the fix the tests must notice.
$f = 'crates/saint-terminal/src/lib.rs'
(Get-Content $f -Raw).Replace('Cursor::new(cfg!(windows))', 'Cursor::new(false)') | Set-Content $f -NoNewline
Run 'WITHOUT the fix' $false @('-p','saint-terminal','--lib','--no-fail-fast')
Write-Host "bad=$script:bad"
exit $script:bad
