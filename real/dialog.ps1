# Presses a button in the app's own native question and prints its words.
param([string]$Button)
Add-Type @"
using System; using System.Text; using System.Collections.Generic; using System.Runtime.InteropServices;
public class W { public delegate bool P(IntPtr h, IntPtr l);
 [DllImport("user32.dll")] public static extern bool EnumWindows(P p, IntPtr l);
 [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr h, P p, IntPtr l);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint p);
 [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32.dll")] public static extern IntPtr PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 public static string T(IntPtr h){ var s=new StringBuilder(500); GetWindowText(h,s,500); return s.ToString(); }
 public static string C(IntPtr h){ var s=new StringBuilder(200); GetClassName(h,s,200); return s.ToString(); }
 public static uint Pid(IntPtr h){ uint p; GetWindowThreadProcessId(h,out p); return p; }
 public static List<IntPtr> Top(){ var l=new List<IntPtr>(); EnumWindows((h,x)=>{ l.Add(h); return true; }, IntPtr.Zero); return l; }
 public static List<IntPtr> Kids(IntPtr w){ var l=new List<IntPtr>(); EnumChildWindows(w,(h,x)=>{ l.Add(h); return true; }, IntPtr.Zero); return l; } }
"@
for ($i = 0; $i -lt 8; $i++) {
  $ids = (Get-Process | Where-Object { $_.ProcessName -like 'truongchat*' }).Id
  $wins = [W]::Top() | Where-Object { $ids -contains [W]::Pid($_) -and [W]::IsWindowVisible($_) }
  foreach ($w in $wins) { foreach ($k in [W]::Kids($w)) {
    if ([W]::C($k) -eq 'Button' -and ([W]::T($k) -replace '&','') -eq $Button) { "$([W]::T($w)): $(([W]::Kids($w) | ForEach-Object { [W]::T($_) } | Where-Object { $_ }) -join ' | ')"; [void][W]::PostMessage($k, 0xF5, 0, 0); "pressed $Button"; exit 0 } } }
  Start-Sleep 1
}
"no question"; $wins | ForEach-Object { "$([W]::C($_)) '$([W]::T($_))' kids: " + (([W]::Kids($_) | ForEach-Object { [W]::C($_) + ':' + [W]::T($_) }) -join ', ') }
