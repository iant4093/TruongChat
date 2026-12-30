# Presses a button in the app's own native question and prints its words.
param([string]$Button)
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$A = [System.Windows.Automation.AutomationElement]; $S = [System.Windows.Automation.TreeScope]; $T = [System.Windows.Automation.Condition]::TrueCondition
$ids = (Get-Process | Where-Object { $_.ProcessName -like 'truongchat*' }).Id
foreach ($w in $A::RootElement.FindAll($S::Children, $T)) {
  if ($ids -notcontains $w.Current.ProcessId) { continue }
  $all = $w.FindAll($S::Subtree, $T)
  $b = $all | Where-Object { $_.Current.Name -eq $Button -and $_.Current.ControlType.ProgrammaticName -match 'Button' } | Select-Object -First 1
  if ($b) { ($all | ForEach-Object { $_.Current.Name } | Where-Object { $_ } | Select-Object -Unique) -join ' | '; $b.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke(); "pressed $Button"; exit 0 }
}
"no question"
