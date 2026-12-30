# Finishes the image after Windows Setup, one stage at a boot, as SYSTEM from the fcvm-finish
# task fcvm-setup.ps1 registers. C:\fcvm\stage names the stage; each ends in a power off.
#   install    in QEMU: compile the .NET native images
#   activate   in Cloud Hypervisor, with a network: activate the evaluation online, then close
#              outbound traffic. Windows binds the activation to the machine it is done on, and
#              the sandboxes' machine is Cloud Hypervisor's, not the installer's (#3211).
#   check      in Cloud Hypervisor as a sandbox runs, with no way out: record the licence state,
#              which the build requires to be Licensed, and remove these tasks
$ErrorActionPreference = 'Continue'
$log = 'C:\fcvm\setup.log'
$stage = (Get-Content C:\fcvm\stage).Trim()
function Slmgr($option) { cscript //nologo C:\Windows\System32\slmgr.vbs $option | Out-String }
& {
"===FCVM-STAGE $stage=== $(Get-Date -Format o)"
Start-Sleep 15
switch ($stage) {
  'install' {
    # Compile the .NET native images now, while the image is being built, so no sandbox does.
    foreach ($fw in 'Framework64', 'Framework') {
      $ngen = "$env:windir\Microsoft.NET\$fw\v4.0.30319\ngen.exe"
      $t = Measure-Command { & $ngen executeQueuedItems /silent | Out-Null }
      "ngen $fw executeQueuedItems: exit $LASTEXITCODE in $([int]$t.TotalSeconds) s"
    }
    Get-WindowsFeature Windows-Defender | Format-List Name, InstallState
    Unregister-ScheduledTask -TaskName fcvm-restart -Confirm:$false
    Set-Content C:\fcvm\stage activate
  }
  'activate' {
    # The guest agent sets the address and the clock, and the network may come up after them.
    foreach ($try in 1..20) {
      $answer = Slmgr /ato
      "try ${try}: $answer"
      if ($answer -match 'Product activated successfully') { break }
      Start-Sleep 10
    }
    Slmgr /dli
    Slmgr /xpr
    Set-NetFirewallProfile -Profile Domain,Public,Private -Enabled True -DefaultInboundAction Block -DefaultOutboundAction Block
    # An enabled allow rule overrides the default block: keep only ours.
    Get-NetFirewallRule -Direction Outbound -Action Allow -Enabled True | Disable-NetFirewallRule
    New-NetFirewallRule -DisplayName 'fcvm namespace' -Direction Outbound -RemoteAddress 10.0.2.1 -Action Allow | Out-Null
    Set-Content C:\fcvm\stage check
  }
  'check' {
    Slmgr /dli
    Slmgr /xpr
    Get-NetFirewallProfile | Format-Table Name, Enabled, DefaultInboundAction, DefaultOutboundAction
    "outbound allow rules: $((Get-NetFirewallRule -Direction Outbound -Action Allow -Enabled True).DisplayName -join ', ')"
    Unregister-ScheduledTask -TaskName fcvm-finish -Confirm:$false
    Remove-Item C:\fcvm\stage
    "fcvm tasks: $((Get-ScheduledTask -TaskName fcvm-*).TaskName -join ', ')"
  }
}
Get-Date -Format o
} *>&1 | Out-File -Encoding utf8 -Append $log
$text = "===FCVM-SETUP-LOG===`n" + (Get-Content -Raw -Encoding utf8 $log) + "`n===FCVM-SETUP-END===`n"
if ($stage -eq 'install') {
  # The image build reads this from COM2 (COM1 is EMS's), which only its QEMU has.
  $p = New-Object System.IO.Ports.SerialPort COM2, 115200
  $p.Open(); $p.Write($text); $p.Close()
} else {
  # Cloud Hypervisor's one serial port is EMS's: activate-image.sh listens in the VM's namespace.
  $bytes = [Text.Encoding]::UTF8.GetBytes($text)
  foreach ($try in 1..60) {
    $c = New-Object Net.Sockets.TcpClient
    try { $c.Connect('10.0.2.1', 4601); $c.GetStream().Write($bytes, 0, $bytes.Length); break }
    catch { Start-Sleep 1 } finally { $c.Close() }
  }
}
Stop-Computer -Force
