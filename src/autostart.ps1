$ErrorActionPreference = 'Stop'
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$scheduler = New-Object -ComObject 'Schedule.Service'
$scheduler.Connect()
$folder = $scheduler.GetFolder('\')
$name = 'TrayTidy-' + $sid

if ($env:TRAYTIDY_AUTOSTART_ACTION -eq 'enable') {
    $task = $scheduler.NewTask(0)
    $task.Principal.UserId = $sid
    $task.Principal.LogonType = 3 # Interactive token
    $task.Settings.DisallowStartIfOnBatteries = $false
    $task.Settings.StopIfGoingOnBatteries = $false
    $task.Settings.ExecutionTimeLimit = 'PT0S'
    $trigger = $task.Triggers.Create(9) # Logon
    $trigger.UserId = $sid
    $action = $task.Actions.Create(0) # Execute
    $action.Path = $env:TRAYTIDY_AUTOSTART_EXE
    $action.Arguments = '--autostart'
    $null = $folder.RegisterTaskDefinition($name, $task, 6, $null, $null, 3, $null)
    exit 0
}

try {
    $registered = $folder.GetTask($name)
} catch [System.IO.FileNotFoundException] {
    exit 2
}
if ($env:TRAYTIDY_AUTOSTART_ACTION -eq 'disable') {
    $folder.DeleteTask($name, 0)
} elseif (!$registered.Enabled) {
    exit 2
}
