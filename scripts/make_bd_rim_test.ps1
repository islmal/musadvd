<#
.SYNOPSIS
Synthesizes a ~19 GiB multi-title Blu-ray stress project that writes close to the outer rim of a
BD-25/BD-RE, optionally builds BDMV + ISO with MusaDVD and verifies the result.

.DESCRIPTION
Everything is generated with ffmpeg lavfi sources (testsrc2 / sine). Plain testsrc2 compresses to a
fraction of any VBR target, so the bulk of the size comes from three "filler" titles with temporal
noise, encoded as Blu-ray compliant H.264 at ~28 Mbit/s: MusaDVD stream-copies them (--bd-video
auto), so their size on disc is known before the build. The three short re-encoded titles add
little on top. Sources therefore take about as much space as the final disc.

Titles (input order = title number; --tv pal):
  1. 01_feature_23976_audio_edge.mkv  30 min 1080p23.976, copy. Audio: AC-3 5.1 640k (eng),
     DTS 5.1 (deu), AC-3 2.0 commentary that ENDS at 60 % (rus, Windows-1251 title bytes = invalid
     UTF-8), AC-3 2.0 track that STARTS 12 s late (jpn, Unicode title). Subs: SRT eng (overlapping
     cues, 150 ms back-to-back bursts, RTL/Greek lines), SRT rus, 1-frame blank PGS placeholder.
     Chapters every 2 min from the file.
  2. 02_interlaced_1080i50.mkv        25 min true 1080i50 (TFF), copy. AC-3 2.0, SRT deu, blank PGS.
  3. 03_720p5994_reencode.mkv          3 min 720p59.94 -> re-encoded to 1080i25; no chapters
     (--chapter-minutes 2 adds them).
  4. 04_1080p25_reencode.mkv           3 min 1080p25 (not a BD format) -> re-encoded to 1080i25.
  5. 05_pgs_torture_23976.mkv         25 min 1080p23.976, copy. SRT eng, SRT rus, ASS jpn (CJK font,
     top-positioned, overlapping the bottom lines), blank PGS. Chapters every 2 min.
  6. 06_longgop_23976.mkv              3 min 1080p23.976, keyint 250 -> rejected for copy, re-encoded.
Menus (layout.json, 1920x1080): two main pages with video thumbnails + overlapping label badges,
3840x2160 background artwork, a cropped image from a 2560x1440 sprite sheet, 3-page chapter menus
for titles 1 and 5, an audio/subtitle settings page for title 1.

.PARAMETER OutDir
Destination folder (needs ~60 GB free with -Build: sources + BDMV + ISO).

.PARAMETER Scale
Multiplies all title lengths (e.g. 0.05 for a quick smoke run of the whole pipeline).

.PARAMETER Build
Also runs musadvd build-dvd + build-iso and verifies BDMV structure and ISO size.

.PARAMETER SkipMedia
Reuse existing sources in OutDir (only regenerate layout/artwork if missing).
#>
[CmdletBinding()]
param(
    [string]$OutDir = ".\bd_rim_test",
    [double]$Scale = 1.0,
    [switch]$Build,
    [switch]$SkipMedia,
    [string]$Musadvd = ""
)

$ErrorActionPreference = "Stop"
# musadvd prints UTF-8 (», –); without this the console shows them in the OEM code page.
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$repoRoot = Split-Path -Parent $PSScriptRoot
$ffmpeg = Join-Path $repoRoot "bin\ffmpeg.exe"
$ffprobe = Join-Path $repoRoot "bin\ffprobe.exe"
if (-not (Test-Path -LiteralPath $ffmpeg)) { throw "bin\ffmpeg.exe not found (copy it in, see CLAUDE.md)." }
if (-not $Musadvd) { $Musadvd = Join-Path $repoRoot "target\release\musadvd.exe" }
if ($Build -and -not (Test-Path -LiteralPath $Musadvd)) { throw "$Musadvd not found: run cargo build --release first." }

New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$out = (Resolve-Path -LiteralPath $OutDir).Path
$needGb = if ($Build) { 60 * $Scale + 2 } else { 22 * $Scale + 1 }
$freeGb = (Get-PSDrive -Name $out.Substring(0, 1)).Free / 1GB
if ($freeGb -lt $needGb) { throw ("{0:N1} GB free on {1}, need ~{2:N0} GB." -f $freeGb, $out.Substring(0, 2), $needGb) }

$utf8 = [Text.UTF8Encoding]::new($false)
function Write-Utf8([string]$Path, [string]$Text) { [IO.File]::WriteAllText($Path, $Text, $utf8) }
function Invoke-Ff([string[]]$A) {
    & $ffmpeg -hide_banner -loglevel error -stats -y @A
    if ($LASTEXITCODE -ne 0) { throw "ffmpeg failed ($LASTEXITCODE): $($A -join ' ')" }
}
function Sec([double]$minutes) { [math]::Max(20, [math]::Round($minutes * 60 * $Scale)) }
function Ts([double]$s, [string]$sep) {
    $t = [TimeSpan]::FromMilliseconds([math]::Round($s * 1000))
    "{0:00}:{1:00}:{2:00}{3}{4:000}" -f [math]::Floor($t.TotalHours), $t.Minutes, $t.Seconds, $sep, $t.Milliseconds
}

# ---- subtitles ---------------------------------------------------------------------------------

$lines = @{
    en = @("The quick brown fox - ""quotes"", 'apostrophes' & <angle> brackets", "Greek: Ελληνικά κείμενα | Hebrew: שלום עולם | Arabic: مرحبا بالعالم")
    ru = @("Съешь же ещё этих мягких французских булок, да выпей чаю", "Ёлка, щука, объём — «кавычки» и тире")
    de = @('Größenänderung: Äpfel, Öl, Übermut — „Anführungszeichen“', "Straße, Maß, Fuß")
    ja = @("いろはにほへと ちりぬるを わかよたれそ", "字幕テスト：漢字・ひらがな・カタカナ")
}

# Cues every 20 s; each 2-min block also gets two overlapping cues and a burst of ten 150 ms cues.
function Get-Cues([double]$dur, [string]$lang, [bool]$torture) {
    $cues = [Collections.Generic.List[object]]::new()
    $n = 0
    for ($t = 2.0; $t -lt $dur - 6; $t += 20) {
        $n++; $cues.Add(@($t, ($t + 4.5), "[$lang $n] $(Ts $t ',')`n$($lines[$lang][$n % 2])"))
    }
    if ($torture) {
        for ($b = 0.0; $b -lt $dur - 50; $b += 120) {
            $cues.Add(@(($b + 30), ($b + 36), "OVERLAP A (30-36 s): top line should stay visible"))
            $cues.Add(@(($b + 33), ($b + 39), "OVERLAP B (33-39 s): starts while A is on screen"))
            for ($i = 0; $i -lt 10; $i++) { $s = $b + 45 + $i * 0.15; $cues.Add(@($s, ($s + 0.15), "Rapid $($i + 1)/10")) }
        }
    }
    $cues | Sort-Object { $_[0] }
}

function New-Srt([string]$path, [double]$dur, [string]$lang, [bool]$torture) {
    $sb = [Text.StringBuilder]::new(); $i = 0
    foreach ($c in Get-Cues $dur $lang $torture) {
        $i++; [void]$sb.Append("$i`n$(Ts $c[0] ',') --> $(Ts $c[1] ',')`n$($c[2])`n`n")
    }
    Write-Utf8 $path $sb.ToString()
}

function New-Ass([string]$path, [double]$dur) {
    $sb = [Text.StringBuilder]::new()
    [void]$sb.Append("[Script Info]`nScriptType: v4.00+`nPlayResX: 1920`nPlayResY: 1080`n`n[V4+ Styles]`n")
    [void]$sb.Append("Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding`n")
    [void]$sb.Append("Style: Top,Yu Gothic,64,&H0000FFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,3,1,8,40,40,60,1`n")
    [void]$sb.Append("Style: Low,Yu Gothic,56,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,3,1,2,40,40,60,1`n`n[Events]`n")
    [void]$sb.Append("Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text`n")
    foreach ($c in Get-Cues $dur "ja" $true) {
        $s = (Ts $c[0] '.').Substring(1, 10); $e = (Ts $c[1] '.').Substring(1, 10)
        $style = if ($c[2] -like "OVERLAP*" -or $c[2] -like "Rapid*") { "Top" } else { "Low" }
        [void]$sb.Append("Dialogue: 0,$s,$e,$style,,0,0,0,,$($c[2] -replace "`n", '\N')`n")
    }
    Write-Utf8 $path $sb.ToString()
}

# One display set at 1 s holding a fully transparent 128x8 bitmap: the dummy tracks commercial
# discs carry so every playlist has the same track list.
function New-BlankSup([string]$path) {
    $seg = {
        param([byte]$kind, [byte[]]$p)
        [byte[]](0x50, 0x47, 0, 1, 0x5F, 0x90, 0, 0, 0, 0, $kind, ($p.Length -shr 8), ($p.Length -band 0xFF)) + $p
    }
    $pcs = [byte[]](0x07, 0x80, 0x04, 0x38, 0x10, 0, 1, 0x80, 0, 0, 1, 0, 0, 0, 0, 0x03, 0x80, 0x03, 0xE8)
    $wds = [byte[]](1, 0, 0x03, 0x80, 0x03, 0xE8, 0, 128, 0, 8)
    $pds = [byte[]](0, 0, 0, 16, 128, 128, 0)
    $rle = [byte[]]@(); for ($y = 0; $y -lt 8; $y++) { $rle += [byte[]](0, 0x40, 0x80, 0, 0) }
    $len = 4 + $rle.Length
    $ods = [byte[]](0, 0, 0, 0xC0, 0, ($len -shr 8), ($len -band 0xFF), 0, 128, 0, 8) + $rle
    $bytes = (& $seg 0x16 $pcs) + (& $seg 0x17 $wds) + (& $seg 0x14 $pds) + (& $seg 0x15 $ods) + (& $seg 0x80 ([byte[]]@()))
    [IO.File]::WriteAllBytes($path, [byte[]]$bytes)
}

# ffmetadata with chapters every 2 min; $streamTitle1251 adds a [STREAM] section whose title is
# written as Windows-1251 bytes (invalid UTF-8, like tags of many Russian rips).
function New-Meta([string]$path, [double]$dur, [string]$streamTitle1251) {
    $sb = [Text.StringBuilder]::new(";FFMETADATA1`n")
    $names = @("Opening – Überblick", "Глава", "第二章", "Scene ""quoted""", "Finale ★")
    $n = 0
    for ($s = 0; $s -lt $dur; $s += 120) {
        $e = [math]::Min($dur, $s + 120); $n++
        [void]$sb.Append("[CHAPTER]`nTIMEBASE=1/1000`nSTART=$([int64]($s * 1000))`nEND=$([int64]($e * 1000))`ntitle=Chapter $n - $($names[$n % $names.Count])`n")
    }
    $bytes = $utf8.GetBytes($sb.ToString())
    if ($streamTitle1251) { $bytes += [Text.Encoding]::GetEncoding(1251).GetBytes("[STREAM]`ntitle=$streamTitle1251`n") }
    [IO.File]::WriteAllBytes($path, [byte[]]$bytes)
}

# ---- video recipes -----------------------------------------------------------------------------

# Copy-eligible High@4.1 with BD GOP and VBV; noise makes the encoder actually spend the bitrate.
function Get-CopyVideo([string]$size, [string]$rate, [int]$keyint, [double]$dur, [bool]$interlaced) {
    $src = "testsrc2=s=${size}:r=$rate,noise=alls=22:allf=t+u"
    if ($interlaced) { $src = "testsrc2=s=${size}:r=50,noise=alls=22:allf=t+u,interlace=scan=tff" }
    $x264 = "keyint=${keyint}:min-keyint=1:nal-hrd=vbr:slices=4"
    $a = @("-f", "lavfi", "-t", "$dur", "-i", $src)
    $enc = @("-c:v", "libx264", "-preset", "superfast", "-profile:v", "high", "-level:v", "4.1", "-pix_fmt", "yuv420p",
        "-bluray-compat", "1", "-b:v", "28M", "-maxrate", "34M", "-bufsize", "30M")
    if ($interlaced) { $x264 += ":tff=1"; $enc += @("-flags", "+ildct+ilme", "-field_order", "tt") }
    return , ($a, ($enc + @("-x264-params", $x264)))
}
function Get-PlainVideo([string]$size, [string]$rate, [double]$dur, [string]$x264) {
    return , (@("-f", "lavfi", "-t", "$dur", "-i", "testsrc2=s=${size}:r=$rate"),
        @("-c:v", "libx264", "-preset", "veryfast", "-profile:v", "high", "-level:v", "4.1", "-pix_fmt", "yuv420p", "-b:v", "6M", "-x264-params", $x264))
}
function Sine([double]$f, [double]$dur, [string]$layout) { @("-f", "lavfi", "-t", "$dur", "-i", "sine=f=${f}:sample_rate=48000,aformat=channel_layouts=$layout") }

$titles = @(
    @{ n = 1; file = "01_feature_23976_audio_edge.mkv"; min = 30 },
    @{ n = 2; file = "02_interlaced_1080i50.mkv"; min = 25 },
    @{ n = 3; file = "03_720p5994_reencode.mkv"; min = 3 },
    @{ n = 4; file = "04_1080p25_reencode.mkv"; min = 3 },
    @{ n = 5; file = "05_pgs_torture_23976.mkv"; min = 25 },
    @{ n = 6; file = "06_longgop_23976.mkv"; min = 3 }
)
foreach ($t in $titles) { $t.path = Join-Path $out $t.file; $t.dur = Sec $t.min }
$tmp = Join-Path $out "_gen"; New-Item -ItemType Directory -Path $tmp -Force | Out-Null
$blank = Join-Path $tmp "blank.sup"; New-BlankSup $blank

if (-not $SkipMedia) {
    $sw = [Diagnostics.Stopwatch]::StartNew()

    # Title 1: audio edge cases. Inputs: 0 video, 1-4 audio, 5-6 SRT, 7 blank PGS, 8 ffmetadata.
    $t = $titles[0]; $d = $t.dur
    Write-Host "==> Title 1 ($d s): 1080p23.976 copy, AC-3/DTS, early-ending + 12 s delayed tracks, cp1251 tag"
    New-Srt "$tmp\t1_en.srt" $d "en" $true; New-Srt "$tmp\t1_ru.srt" $d "ru" $false
    New-Meta "$tmp\t1.meta" $d "Комментарий режиссёра (cp1251)"
    $v = Get-CopyVideo "1920x1080" "24000/1001" 24 $d $false
    Invoke-Ff ($v[0] + (Sine 440 $d "5.1") + (Sine 550 $d "5.1") + (Sine 330 ([math]::Round($d * 0.6)) "stereo") +
        @("-itsoffset", "12") + (Sine 880 ($d - 12) "stereo") +
        @("-i", "$tmp\t1_en.srt", "-i", "$tmp\t1_ru.srt", "-i", $blank, "-f", "ffmetadata", "-i", "$tmp\t1.meta") +
        @("-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:a", "-map", "4:a", "-map", "5:s", "-map", "6:s", "-map", "7:s",
            "-map_chapters", "8", "-map_metadata:s:a:2", "8:s:0") + $v[1] +
        @("-c:a:0", "ac3", "-b:a:0", "640k", "-c:a:1", "dca", "-b:a:1", "1536k", "-strict", "-2", "-c:a:2", "ac3", "-b:a:2", "192k", "-c:a:3", "ac3", "-b:a:3", "192k",
            "-c:s:0", "srt", "-c:s:1", "srt", "-c:s:2", "copy",
            "-metadata:s:a:0", "language=eng", "-metadata:s:a:0", "title=English 5.1 (440 Hz)",
            "-metadata:s:a:1", "language=deu", "-metadata:s:a:1", "title=Deutsch DTS 5.1 – Größe & Maß",
            "-metadata:s:a:2", "language=rus",
            "-metadata:s:a:3", "language=jpn", "-metadata:s:a:3", "title=日本語 解説 «starts +12 s» 🎬",
            "-metadata:s:s:0", "language=eng", "-metadata:s:s:0", "title=English (overlaps, bursts, RTL)",
            "-metadata:s:s:1", "language=rus", "-metadata:s:s:1", "title=Русские субтитры",
            "-metadata:s:s:2", "language=eng", "-metadata:s:s:2", "title=Dummy (1 blank frame)",
            $t.path))

    $t = $titles[1]; $d = $t.dur
    Write-Host "==> Title 2 ($d s): true 1080i50 TFF copy"
    New-Srt "$tmp\t2_de.srt" $d "de" $true; New-Meta "$tmp\t2.meta" $d ""
    $v = Get-CopyVideo "1920x1080" "25" 25 $d $true
    Invoke-Ff ($v[0] + (Sine 523 $d "stereo") + @("-i", "$tmp\t2_de.srt", "-i", $blank, "-f", "ffmetadata", "-i", "$tmp\t2.meta") +
        @("-map", "0:v", "-map", "1:a", "-map", "2:s", "-map", "3:s", "-map_chapters", "4") + $v[1] +
        @("-c:a", "ac3", "-b:a", "224k", "-c:s:0", "srt", "-c:s:1", "copy",
            "-metadata:s:a:0", "language=deu", "-metadata:s:s:0", "language=deu", "-metadata:s:s:1", "language=deu", $t.path))

    $t = $titles[2]; $d = $t.dur
    Write-Host "==> Title 3 ($d s): 720p59.94 (re-encode)"
    $v = Get-PlainVideo "1280x720" "60000/1001" $d "keyint=60"
    Invoke-Ff ($v[0] + (Sine 330 $d "stereo") + @("-map", "0:v", "-map", "1:a") + $v[1] + @("-c:a", "ac3", "-b:a", "192k", "-metadata:s:a:0", "language=eng", $t.path))

    $t = $titles[3]; $d = $t.dur
    Write-Host "==> Title 4 ($d s): 1080p25 (re-encode to 1080i25)"
    $v = Get-PlainVideo "1920x1080" "25" $d "keyint=25"
    Invoke-Ff ($v[0] + (Sine 392 $d "5.1") + @("-map", "0:v", "-map", "1:a") + $v[1] + @("-c:a", "dca", "-b:a", "1536k", "-strict", "-2", "-metadata:s:a:0", "language=fra", $t.path))

    $t = $titles[4]; $d = $t.dur
    Write-Host "==> Title 5 ($d s): 1080p23.976 copy, PGS torture"
    New-Srt "$tmp\t5_en.srt" $d "en" $true; New-Srt "$tmp\t5_ru.srt" $d "ru" $true; New-Ass "$tmp\t5_ja.ass" $d; New-Meta "$tmp\t5.meta" $d ""
    $v = Get-CopyVideo "1920x1080" "24000/1001" 24 $d $false
    Invoke-Ff ($v[0] + (Sine 600 $d "5.1") + @("-i", "$tmp\t5_en.srt", "-i", "$tmp\t5_ru.srt", "-i", "$tmp\t5_ja.ass", "-i", $blank, "-f", "ffmetadata", "-i", "$tmp\t5.meta") +
        @("-map", "0:v", "-map", "1:a", "-map", "2:s", "-map", "3:s", "-map", "4:s", "-map", "5:s", "-map_chapters", "6") + $v[1] +
        @("-c:a", "ac3", "-b:a", "448k", "-c:s:0", "srt", "-c:s:1", "srt", "-c:s:2", "ass", "-c:s:3", "copy",
            "-metadata:s:a:0", "language=eng", "-metadata:s:s:0", "language=eng", "-metadata:s:s:1", "language=rus",
            "-metadata:s:s:2", "language=jpn", "-metadata:s:s:2", "title=日本語 (ASS, top)", "-metadata:s:s:3", "language=jpn", $t.path))

    $t = $titles[5]; $d = $t.dur
    Write-Host "==> Title 6 ($d s): 1080p23.976 keyint 250 (copy rejected, re-encode)"
    New-Meta "$tmp\t6.meta" $d ""
    $v = Get-PlainVideo "1920x1080" "24000/1001" $d "keyint=250:min-keyint=250:scenecut=0"
    Invoke-Ff ($v[0] + (Sine 700 $d "stereo") + @("-f", "ffmetadata", "-i", "$tmp\t6.meta", "-map", "0:v", "-map", "1:a", "-map_chapters", "2") + $v[1] +
        @("-c:a", "ac3", "-b:a", "192k", "-metadata:s:a:0", "language=eng", $t.path))
    Write-Host ("==> Sources done in {0:N1} min" -f $sw.Elapsed.TotalMinutes)
}

# ---- artwork -----------------------------------------------------------------------------------

$art = @{ main = "$tmp\bg_main_3840x2160.png"; chap = "$tmp\bg_chapters_3840x2160.png"; set = "$tmp\bg_settings_3840x2160.png"; sprite = "$tmp\sprite_2560x1440.png" }
if (-not (Test-Path $art.main)) {
    Write-Host "==> Artwork (3840x2160 backgrounds, 2560x1440 sprite sheet)"
    Invoke-Ff @("-f", "lavfi", "-i", "mandelbrot=s=3840x2160:start_scale=2.5", "-frames:v", "1", $art.main)
    Invoke-Ff @("-f", "lavfi", "-i", "gradients=s=3840x2160:n=6:seed=7,noise=alls=12:allf=u", "-frames:v", "1", $art.chap)
    Invoke-Ff @("-f", "lavfi", "-i", "gradients=s=3840x2160:n=3:seed=42:type=radial", "-frames:v", "1", $art.set)
    Invoke-Ff @("-f", "lavfi", "-i", "testsrc2=s=2560x1440", "-frames:v", "1", $art.sprite)
}

# ---- layout ------------------------------------------------------------------------------------

function El([string]$id, [hashtable]$content, [double]$x, [double]$y, [double]$w, [double]$h, $action) {
    $e = [ordered]@{ id = $id; x = $x; y = $y; w = $w; h = $h; rotation = 0; opacity = 1.0; action = $action }
    foreach ($k in $content.Keys) { $e[$k] = $content[$k] }
    $e
}
function Txt([string]$text, [double]$size, [string]$align = "left", [string]$bg = "") {
    $c = @{ type = "text"; text = $text; font = "Arial"; size = $size; color = "#FFFFFF"; align = $align; bold = $false; italic = $false; shadow = $true; wrap = $false }
    if ($bg) { $c.bgColor = $bg; $c.bgOpacity = 0.7; $c.padding = 6 }
    $c
}
function Vid([int]$title, [double]$start) { @{ type = "video"; title = $title; startSecs = $start; fit = "cover" } }
function Menu([string]$id, [string]$name, [string]$role, $title, [string]$bg, [object[]]$elements) {
    [ordered]@{ id = $id; name = $name; role = $role; title = $title; durationSecs = 15.0
        background = [ordered]@{ color = "#101820"; image = $bg; blur = 0.0; gradientOverlay = "bottomDark" }
        audio = @{ type = "none" }; elements = $elements }
}
function Act-Menu([string]$m) { @{ type = "menu"; menu = $m } }

# Thumbnail grid: 3 per row, each with a label badge overlapping its lower edge (cropped layers).
function Grid([object[]]$items) {
    $els = @(); $i = 0
    foreach ($it in $items) {
        $x = 150 + ($i % 3) * 560; $y = 230 + [math]::Floor($i / 3) * 360
        $els += El "thumb$i" (Vid $it.title $it.start) $x $y 480 270 $it.action
        $els += El "badge$i" (Txt $it.label 26 "left" "#000000") ($x + 10) ($y + 220) 460 44 $null
        $i++
    }
    $els
}

$mainItems = 1..6 | ForEach-Object { @{ title = $_; start = [math]::Min(60, $titles[$_ - 1].dur / 3); action = @{ type = "playTitle"; title = $_ }; label = "▶ Title $_ – $($titles[$_ - 1].file.Substring(3, 16))" } }
$menus = @()
$menus += Menu "main1" "Main (1/2)" "title" $null $art.main (@(
        (El "head" (Txt "MusaDVD BD-RE outer-rim stress test" 60) 120 60 1400 90 $null),
        (El "logo" @{ type = "image"; src = $art.sprite; fit = "cover"; crop = @{ x = 0.62; y = 0.05; w = 0.3; h = 0.3 } } 1560 40 240 135 $null)
    ) + (Grid $mainItems[0..2]) + @(
        (El "all" (Txt "Play All" 40) 150 900 400 70 @{ type = "playAll" }),
        (El "ch1" (Txt "Chapters T1" 40) 600 900 400 70 (Act-Menu "ch1_1")),
        (El "set1" (Txt "Audio/Subs T1" 40) 1050 900 400 70 (Act-Menu "set1")),
        (El "next" (Txt "Next ►" 40 "right") 1500 900 300 70 (Act-Menu "main2"))))
$menus[0].introSecs = 2.0
$menus[0].elements[0].intro = @(@{ t = 0.0; x = 120; y = 0; w = 1400; h = 90; opacity = 0.0 }, @{ t = 1.5; x = 120; y = 60; w = 1400; h = 90; opacity = 1.0 })
$menus[0].audio = @{ type = "title"; title = 1; startSecs = 30 }
$menus += Menu "main2" "Main (2/2)" "title" $null $art.main ((Grid $mainItems[3..5]) + @(
        (El "ch5" (Txt "Chapters T5" 40) 150 900 400 70 (Act-Menu "ch5_1")),
        (El "prev" (Txt "◄ Back" 40) 1500 900 300 70 (Act-Menu "main1"))))

foreach ($tn in 1, 5) {
    $count = [math]::Ceiling($titles[$tn - 1].dur / 120)
    $pages = [math]::Ceiling($count / 6)
    for ($p = 1; $p -le $pages; $p++) {
        $items = @(); for ($c = ($p - 1) * 6 + 1; $c -le [math]::Min($count, $p * 6); $c++) {
            $items += @{ title = $tn; start = ($c - 1) * 120 + 5; action = @{ type = "playChapter"; title = $tn; chapter = $c }; label = "Chapter $c · $(Ts (($c - 1) * 120) ',' | ForEach-Object { $_.Substring(0, 8) })" }
        }
        $nav = @((El "home" (Txt "Main menu" 36) 150 960 360 60 (Act-Menu "main1")))
        if ($p -gt 1) { $nav += El "prev" (Txt "◄ Page $($p - 1)" 36) 1000 960 360 60 (Act-Menu "ch${tn}_$($p - 1)") }
        if ($p -lt $pages) { $nav += El "next" (Txt "Page $($p + 1) ►" 36 "right") 1420 960 360 60 (Act-Menu "ch${tn}_$($p + 1)") }
        $menus += Menu "ch${tn}_$p" "Title $tn chapters ($p/$pages)" "root" $tn $art.chap (@((El "head" (Txt "Title $tn – chapters, page $p of $pages" 50) 120 80 1600 80 $null)) + (Grid $items) + $nav)
    }
}

# Settings for title 1: source indices 1-4 audio, 5-7 subtitles (see the -map order above).
$setEls = @((El "head" (Txt "Title 1 – audio & subtitles" 50) 120 80 1600 80 $null))
$opts = @(("Audio: English 5.1 AC-3", @{ type = "setAudio"; source = 1 }), ("Audio: Deutsch DTS 5.1", @{ type = "setAudio"; source = 2 }),
    ("Audio: Commentary (ends early)", @{ type = "setAudio"; source = 3 }), ("Audio: 日本語 (+12 s)", @{ type = "setAudio"; source = 4 }),
    ("Subs: English", @{ type = "setSubtitle"; source = 5 }), ("Subs: Русский", @{ type = "setSubtitle"; source = 6 }),
    ("Subs: Dummy PGS", @{ type = "setSubtitle"; source = 7 }), ("Subs: Off", @{ type = "setSubtitle"; source = $null }))
for ($i = 0; $i -lt $opts.Count; $i++) {
    $setEls += El "o$i" (Txt $opts[$i][0] 36) (150 + [math]::Floor($i / 4) * 820) (230 + ($i % 4) * 110) 760 80 $opts[$i][1]
}
$setEls += El "play" (Txt "Play title 1" 40) 150 900 400 70 @{ type = "playTitle"; title = 1 }
$setEls += El "back" (Txt "Main menu" 40) 1400 900 400 70 (Act-Menu "main1")
$menus += Menu "set1" "Title 1 settings" "settings" 1 $art.set $setEls

$layoutPath = Join-Path $out "layout.json"
$layout = [ordered]@{ version = 1; canvas = @{ width = 1920; height = 1080 }; highlight = @{ color = "#FFD200"; selectColor = "#FF6A00"; opacity = 0.85 }; animations = $true; menus = $menus }
Write-Utf8 $layoutPath ($layout | ConvertTo-Json -Depth 30)
Write-Host "==> Layout: $layoutPath ($($menus.Count) menus)"

foreach ($t in $titles) {
    $info = & $ffprobe -v error -show_entries "stream=index,codec_type,codec_name,width,height,r_frame_rate,field_order" -of "compact=p=0:nk=1" $t.path
    Write-Host ("  {0} {1:N2} GiB" -f $t.file, ((Get-Item $t.path).Length / 1GB)); $info | ForEach-Object { Write-Host "    $_" }
}
if (-not $Build) { return }

# ---- build + verify ----------------------------------------------------------------------------

$proj = "BD_RIM"; $bdOut = Join-Path $out "out"; $iso = Join-Path $out "$proj.iso"
$log = Join-Path $out "build.log"
# musadvd writes to "BD_RIM (2)" when BD_RIM exists, so a rerun would otherwise ISO the old disc.
Get-ChildItem -LiteralPath $bdOut -Directory -Filter "$proj*" -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force
Write-Host "==> musadvd build-dvd (log: $log)"
$sw = [Diagnostics.Stopwatch]::StartNew()
# Windows PowerShell turns redirected stderr lines into error records ("Stop" would make them fatal);
# "$_" prints them as plain text.
$ErrorActionPreference = "Continue"
# A program that cannot start leaves $LASTEXITCODE untouched (0 from ffmpeg): preset a failure.
$global:LASTEXITCODE = -1
& $Musadvd build-dvd --disc bd25 --tv pal --bd-video auto --bd-audio auto --chapter-minutes 2 --motion-menu --project-name $proj `
    --layout $layoutPath --output $bdOut --input ($titles | ForEach-Object { $_.path }) 2>&1 | ForEach-Object { "$_" } | Tee-Object -FilePath $log
if ($LASTEXITCODE -ne 0) { throw "build-dvd failed ($LASTEXITCODE), see $log" }
Write-Host ("==> BDMV built in {0:N1} min" -f $sw.Elapsed.TotalMinutes)
$global:LASTEXITCODE = -1
& $Musadvd build-iso (Join-Path $bdOut $proj) --as-disc --label $proj --output $iso 2>&1 | ForEach-Object { "$_" } | Tee-Object -FilePath $log -Append
if ($LASTEXITCODE -ne 0) { throw "build-iso failed ($LASTEXITCODE)" }
$ErrorActionPreference = "Stop"

$bd = Join-Path $bdOut "$proj\BDMV"
$problems = @()
foreach ($f in "index.bdmv", "MovieObject.bdmv", "BACKUP\index.bdmv", "BACKUP\MovieObject.bdmv") { if (-not (Test-Path "$bd\$f")) { $problems += "missing BDMV\$f" } }
if (-not (Test-Path (Join-Path $bdOut "$proj\CERTIFICATE"))) { $problems += "missing CERTIFICATE" }
$mpls = @(Get-ChildItem "$bd\PLAYLIST" -Filter *.mpls); $clpi = @(Get-ChildItem "$bd\CLIPINF" -Filter *.clpi); $m2ts = @(Get-ChildItem "$bd\STREAM" -Filter *.m2ts)
if ($mpls.Count -lt $titles.Count) { $problems += "only $($mpls.Count) playlists for $($titles.Count) titles" }
if ($clpi.Count -ne $m2ts.Count) { $problems += "$($clpi.Count) CLPI vs $($m2ts.Count) M2TS" }
foreach ($m in $m2ts | Sort-Object Length -Descending | Select-Object -First 6) {
    $s = & $ffprobe -v error -show_entries "stream=codec_name,width,height,r_frame_rate" -of "compact=p=0:nk=1" $m.FullName
    Write-Host ("  {0} {1:N2} GiB: {2}" -f $m.Name, ($m.Length / 1GB), ($s -join " | "))
}
# BD-RE SL user capacity: 12,219,392 sectors without spare areas, 11,826,176 with the default ones.
$isoBytes = (Get-Item $iso).Length
$withSpare = 11826176L * 2048; $limit = [math]::Min($withSpare, [int64](22.8 * 1GB))
Write-Host ("==> ISO {0:N0} bytes = {1:N3} GiB ({2:N0} sectors); BD-RE with spare areas holds {3:N3} GiB, limit {4:N3} GiB" -f $isoBytes, ($isoBytes / 1GB), ($isoBytes / 2048), ($withSpare / 1GB), ($limit / 1GB))
if ($isoBytes -gt $limit) { $problems += "ISO exceeds the limit" }
if ($Scale -eq 1.0 -and $isoBytes -lt 16GB) { $problems += "ISO below 16 GiB, the outer rim is not reached" }
Write-Host ("==> {0} playlists, {1} clips" -f $mpls.Count, $m2ts.Count)
if ($problems) { $problems | ForEach-Object { Write-Warning $_ }; throw "verification failed" }
Write-Host "==> OK: $iso"
