$ErrorActionPreference = 'Continue'; mkdir shots -Force | Out-Null
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
function Shot($n) { $b = [Windows.Forms.SystemInformation]::VirtualScreen; $i = New-Object Drawing.Bitmap $b.Width, $b.Height; [Drawing.Graphics]::FromImage($i).CopyFromScreen($b.Location, [Drawing.Point]::Empty, $b.Size); $i.Save("$PWD/shots/$n.png") }
function Ours { Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -like '*Saint Hyper Agent*' -or $_.Name -like 'saint-*' } }
$bad = 0
$setup = Get-ChildItem app -Recurse -Filter *setup.exe | Select-Object -First 1
Write-Host "signature: $((Get-AuthenticodeSignature $setup.FullName).Status)"
$p = Start-Process $setup.FullName '/S' -Wait -PassThru; Write-Host "installer exit $($p.ExitCode)"
$exe = Get-ChildItem "$env:LOCALAPPDATA", "$env:ProgramFiles" -Recurse -Filter 'saint-desktop.exe' -ErrorAction SilentlyContinue | Select-Object -First 1
if (!$exe) { Write-Host 'BAD: not installed'; exit 1 }
Write-Host "installed $($exe.FullName) version $($exe.VersionInfo.ProductVersion)"
foreach ($round in 1, 2) {
  $a = Start-Process $exe.FullName -PassThru -RedirectStandardError "shots/err$round.log" -RedirectStandardOutput "shots/out$round.log"
  Start-Sleep 30; Shot "start$round"
  Write-Host "ROUND $round alive=$(!$a.HasExited) title=$((Get-Process -Id $a.Id -ErrorAction SilentlyContinue).MainWindowTitle)"
  Ours | ForEach-Object { Write-Host "  $($_.ProcessId) $($_.Name)" }
  $srv = Ours | Where-Object Name -eq 'saint-server.exe' | Select-Object -First 1
  $port = if ($srv) { (Get-NetTCPConnection -OwningProcess $srv.ProcessId -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1).LocalPort }
  if ($port) { try { $r = Invoke-WebRequest "http://127.0.0.1:$port/" -UseBasicParsing -TimeoutSec 10; Write-Host "  server on ${port}: $($r.StatusCode) $($r.RawContentLength) bytes" } catch { Write-Host "  server on ${port}: $_" } } else { Write-Host 'BAD: no server'; $bad++ }
  if ($a.HasExited) { $bad++ } else { $null = (Get-Process -Id $a.Id).CloseMainWindow() }
  Start-Sleep 12; Shot "closed$round"
  $left = @(Ours); Write-Host "  after closing the window: $($left.Count) processes: $($left.Name -join ',')"
  if ($left) { taskkill /PID $a.Id /F 2>&1 | Out-Null; Start-Sleep 6; $left = @(Ours); Write-Host "  after killing the app: $($left.Count): $($left.Name -join ',')"; if ($left) { $bad++; $left | ForEach-Object { taskkill /PID $_.ProcessId /T /F | Out-Null } } }
}
Get-ChildItem "$env:USERPROFILE\.saint\userdata" -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "  data: $($_.Name)" }
Write-Host "bad=$bad"; exit $bad
