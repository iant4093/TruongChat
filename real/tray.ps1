# Clicks the app's real tray icon, opening the hidden-icons flyout first when it is there.
param([string]$Name)
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms
Add-Type @"
using System; using System.Runtime.InteropServices;
public class M { [DllImport("user32.dll")] public static extern bool SetCursorPos(int x,int y); [DllImport("user32.dll")] public static extern void mouse_event(uint f,uint x,uint y,uint d,UIntPtr e);
 public static void Click(int x,int y){ SetCursorPos(x,y); System.Threading.Thread.Sleep(150); mouse_event(2,0,0,0,UIntPtr.Zero); System.Threading.Thread.Sleep(60); mouse_event(4,0,0,0,UIntPtr.Zero);} }
"@
$root = [System.Windows.Automation.AutomationElement]::RootElement
$scope = [System.Windows.Automation.TreeScope]
function Buttons { $c = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button)
  foreach ($w in $root.FindAll($scope::Children, [System.Windows.Automation.Condition]::TrueCondition)) { if ($w.Current.ClassName -match 'Shell_TrayWnd|Overflow|NotifyIcon') { $w.FindAll($scope::Descendants, $c) } } }
function ClickOn($b) { $r = $b.Current.BoundingRectangle; [M]::Click([int]($r.X + $r.Width/2), [int]($r.Y + $r.Height/2)) }
$icon = Buttons | Where-Object { $_.Current.Name -like "$Name*" -and $_.Current.Name -notmatch 'running window|pinned' } | Select-Object -First 1
if (-not $icon) {
  $more = Buttons | Where-Object { $_.Current.Name -match 'Hidden Icons|chevron' } | Select-Object -First 1
  if ($more) { ClickOn $more; Start-Sleep -Milliseconds 1500 }
  $icon = Buttons | Where-Object { $_.Current.Name -like "$Name*" -and $_.Current.Name -notmatch 'running window|pinned' } | Select-Object -First 1
}
Buttons | ForEach-Object { "button: " + $_.Current.Name + " " + $_.Current.BoundingRectangle }
if (-not $icon) { "NO ICON"; exit 1 }
ClickOn $icon; "clicked"
