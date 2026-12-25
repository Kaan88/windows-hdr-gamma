$task_path = "\" + $env:USERDOMAIN + "\" + $env:USERNAME + "\"
Get-ScheduledTask -TaskName "windows-hdr-gamma" -TaskPath $task_path
