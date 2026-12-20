$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $PSScriptRoot
$bin = [IO.Directory]::CreateDirectory((Join-Path $PSScriptRoot 'bin')).FullName
$ffmpeg = Join-Path $bin 'ffmpeg.exe'
if (-not (Test-Path -LiteralPath $ffmpeg)) {
    Invoke-WebRequest -Uri 'https://raw.githubusercontent.com/imageio/imageio-binaries/f8f64710ea88e7e4a352c0f7d8c0deac9f5fd685/ffmpeg/ffmpeg-win-x86_64-v7.1.exe' -OutFile $ffmpeg
}
if ((Get-FileHash -LiteralPath $ffmpeg -Algorithm SHA256).Hash -ne '2CE797A0F88D7F067180338FB227F7B1928EA727BD9A4D7A1D022F7C52AF71A3') {
    throw 'FFmpeg SHA256 mismatch.'
}
$assets = [IO.Directory]::CreateDirectory((Join-Path $PSScriptRoot 'target\branding')).FullName
$source = Get-Content -LiteralPath .\src\main.rs -Raw -Encoding UTF8
$start = $source.IndexOf('fn logo_pixels(')
$end = $source.IndexOf('// Local artwork', $start)
if ($end -le $start) { throw 'Cannot locate logo_pixels.' }
$writer = @'
fn main() -> std::io::Result<()> {
 let edges=[16u32,20,24,32,40,48,64,128,256];let mut data:Vec<u8>=vec![0,0,1,0,edges.len() as u8,0];let mut images=Vec::<u8>::new();
 for edge in edges{let px=logo_pixels(edge);let mut dib=vec![];
 for n in [40u32,edge,edge*2,0x0020_0001,0,edge*edge*4,0,0,0,0]{dib.extend(n.to_le_bytes());}
 for y in (0..edge).rev(){for x in 0..edge{let i=4*(y*edge+x)as usize;dib.extend([px[i+2],px[i+1],px[i],px[i+3]]);}}
 dib.resize(dib.len()+(4*edge.div_ceil(32)*edge)as usize,0);
 data.extend([edge as u8,edge as u8,0,0,1,0,32,0]); data.extend((dib.len()as u32).to_le_bytes()); data.extend(((6+16*edges.len()+images.len()) as u32).to_le_bytes());images.extend(dib);
 }data.extend(images);std::fs::write("studio.ico",data)
}
'@
$rcText = @'
101 ICON "studio.ico"
1 VERSIONINFO
FILEVERSION 0,1,0,0
PRODUCTVERSION 0,1,0,0
FILETYPE 1
FILEOS 0x40004
BEGIN
 BLOCK "StringFileInfo"
 BEGIN
  BLOCK "040904B0"
  BEGIN
   VALUE "FileDescription", "Screen Studio"
   VALUE "FileVersion", "0.1.0"
   VALUE "ProductName", "Screen Studio"
   VALUE "ProductVersion", "0.1.0"
   VALUE "OriginalFilename", "ScreenStudio.exe"
  END
 END
 BLOCK "VarFileInfo"
 BEGIN
  VALUE "Translation", 0x409, 1200
 END
END
'@
Push-Location -LiteralPath $assets
try {
    [IO.File]::WriteAllText((Join-Path $assets 'mark.rs'), $source.Substring($start,$end-$start) + $writer)
    Set-Content -LiteralPath .\studio.rc -Value $rcText -Encoding Ascii
    rustc.exe --edition 2021 -O mark.rs -o mark.exe
    if ($LASTEXITCODE) { throw 'Icon helper failed to compile.' }
    .\mark.exe
    if ($LASTEXITCODE) { throw 'Icon generation failed.' }
    $rc = (Get-ChildItem -Path 'C:\Program Files (x86)\Windows Kits\10\bin\*\x64\rc.exe' -File | Sort-Object FullName -Descending | Select-Object -First 1).FullName
    & $rc /nologo /fo studio.res studio.rc
    if ($LASTEXITCODE) { throw 'Resource build failed.' }
} finally { Pop-Location }
$resource = Join-Path $assets 'studio.res'
$oldFlags = $env:RUSTFLAGS
try {
    $env:RUSTFLAGS = '-C target-feature=+crt-static'
    cargo.exe rustc --target x86_64-pc-windows-msvc --release --locked --bin screen-studio -- -C "link-arg=$resource"
    if ($LASTEXITCODE) { throw 'Release build failed.' }
} finally { $env:RUSTFLAGS = $oldFlags }
$null = [IO.Directory]::CreateDirectory((Join-Path $PSScriptRoot 'target\release'))
Copy-Item -LiteralPath .\target\x86_64-pc-windows-msvc\release\screen-studio.exe -Destination .\target\release\ScreenStudio.exe -Force
Get-Item -LiteralPath .\target\release\ScreenStudio.exe
