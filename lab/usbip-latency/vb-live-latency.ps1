# Use only the vendor's visible, documented live Latency menu.
# No registry changes or private driver API. Run on disposable Windows runner.
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class VbPanelMenu {
 [DllImport("user32.dll")] public static extern IntPtr GetMenu(IntPtr h);
 [DllImport("user32.dll")] public static extern IntPtr GetSubMenu(IntPtr h,int pos);
 [DllImport("user32.dll")] public static extern int GetMenuItemCount(IntPtr h);
 [DllImport("user32.dll",CharSet=CharSet.Unicode)] public static extern int GetMenuString(IntPtr h,uint pos,StringBuilder s,int n,uint flags);
 [DllImport("user32.dll")] public static extern uint GetMenuItemID(IntPtr h,int pos);
 [DllImport("user32.dll",SetLastError=true)] public static extern IntPtr SendMessageTimeout(IntPtr h,uint msg,UIntPtr w,IntPtr l,uint flags,uint timeout,out UIntPtr result);
 [StructLayout(LayoutKind.Sequential)] public struct Rect {public int Left,Top,Right,Bottom;}
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h,out Rect r);
 [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h,IntPtr dc,uint flags);
}
'@
Add-Type -AssemblyName System.Drawing
function Open-VbPanel([string]$Path='vb-original/VBCABLE_ControlPanel.exe') {
 $exe=(Resolve-Path -LiteralPath $Path).Path
 $sig=Get-AuthenticodeSignature $exe
 Write-Host "VB control panel signature: $($sig.Status)"
 if($sig.Status -ne 'Valid'){throw 'Control panel signature not valid'}
 $p=Start-Process -FilePath $exe -WorkingDirectory (Split-Path $exe) -PassThru
 for($i=0;$i -lt 20;$i++){
  Start-Sleep 1
  $p.Refresh()
  if($p.HasExited){throw 'Control panel exited'}
  if($p.MainWindowHandle -ne [IntPtr]::Zero){return $p}
 }
 Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
 throw 'No interactive VB control panel window on this runner'
}
function Get-VbMenuText($h,$i){
 $buf=[Text.StringBuilder]::new(512)
 [void][VbPanelMenu]::GetMenuString($h,[uint32]$i,$buf,$buf.Capacity,0x400)
 return ($buf.ToString() -replace '&','').Trim()
}
function Save-VbPanel($p,$file){
 $p.Refresh()
 $r=New-Object VbPanelMenu+Rect
 if(-not [VbPanelMenu]::GetWindowRect($p.MainWindowHandle,[ref]$r)){throw 'Cannot read panel bounds'}
 $width=$r.Right-$r.Left; $height=$r.Bottom-$r.Top
 if($width -lt 100 -or $height -lt 100 -or $width -gt 4096 -or $height -gt 4096){throw 'Invalid panel size'}
 $bitmap=[Drawing.Bitmap]::new($width,$height)
 $g=[Drawing.Graphics]::FromImage($bitmap)
 try{
  $dc=$g.GetHdc()
  try{$ok=[VbPanelMenu]::PrintWindow($p.MainWindowHandle,$dc,2)}
  finally{$g.ReleaseHdc($dc)}
  if(-not $ok){throw 'PrintWindow failed'}
  $colors=[Collections.Generic.HashSet[int]]::new()
  for($x=0;$x -lt $width;$x+=16){for($y=0;$y -lt $height;$y+=16){[void]$colors.Add($bitmap.GetPixel($x,$y).ToArgb())}}
  if($colors.Count -lt 5){throw 'Panel capture appears blank'}
  $bitmap.Save([IO.Path]::GetFullPath($file),[Drawing.Imaging.ImageFormat]::Png)
 }finally{$g.Dispose();$bitmap.Dispose()}
}
function Set-VbLiveLatency($p,[int]$samples,$label,[string]$EvidenceDir='results'){
 $p.Refresh()
 $hwnd=$p.MainWindowHandle
 $root=[VbPanelMenu]::GetMenu($hwnd)
 if($root -eq [IntPtr]::Zero){throw 'Native control-panel menu unavailable'}
 $latency=[IntPtr]::Zero
 for($i=0;$i -lt [VbPanelMenu]::GetMenuItemCount($root);$i++){
  $name=Get-VbMenuText $root $i
  Write-Host "VB_MENU_TOP $name"
  if($name -eq 'Latency'){$latency=[VbPanelMenu]::GetSubMenu($root,$i)}
 }
 if($latency -eq [IntPtr]::Zero){throw 'Documented live Latency menu absent'}
 $choices=@()
 $factor=[int]($samples/3)
 for($i=0;$i -lt [VbPanelMenu]::GetMenuItemCount($latency);$i++){
  $name=Get-VbMenuText $latency $i
  Write-Host "VB_MENU_ITEM $name"
  if($name -match "^Set Current Latency:\s*(?:3\s*x\s*$factor|$samples)\s*smp\b"){
   $id=[VbPanelMenu]::GetMenuItemID($latency,$i)
   if($id -ne [uint32]::MaxValue){$choices+=@(@{id=$id;name=$name})}
  }
 }
 if($choices.Count -ne 1){throw "No unique documented live setting for $samples samples"}
 Save-VbPanel $p (Join-Path $EvidenceDir "$label-before.png")
 $reply=[UIntPtr]::Zero
 $ok=[VbPanelMenu]::SendMessageTimeout($hwnd,0x111,[UIntPtr]::new([uint32]$choices[0].id),[IntPtr]::Zero,2,5000,[ref]$reply)
 if($ok -eq [IntPtr]::Zero){throw 'Live menu command did not complete'}
 Start-Sleep 2
 Save-VbPanel $p (Join-Path $EvidenceDir "$label-after.png")
 Write-Host "VB_LATENCY_REQUEST samples=$samples menu=$($choices[0].name) evidence=$label-after.png status=unverified_until_panel_image_review"
}
