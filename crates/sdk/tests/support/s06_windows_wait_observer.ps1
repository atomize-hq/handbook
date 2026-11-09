param([uint32]$ChildPid,[uint32]$Tid,[string]$RawHandle,[string]$EvidenceDir)
$ErrorActionPreference='Stop';
$d=$EvidenceDir;
Add-Type -Path "$PSScriptRoot/s06_windows_wait_observer.cs"
$ph=[IntPtr]::Zero;
$th=[IntPtr]::Zero
try {

    $ph=[Native]::OpenProcess(0x450,$false,$ChildPid);
    if($ph -eq [IntPtr]::Zero){
        throw "OpenProcess error=$([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
    }
    $th=[Native]::OpenThread(0x40,$false,$Tid);
    if($th -eq [IntPtr]::Zero){
        throw "OpenThread error=$([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
    }
    $child=[Diagnostics.Process]::GetProcessById($ChildPid)
    $local=[Diagnostics.Process]::GetCurrentProcess().Modules | Where-Object ModuleName -ieq 'ntdll.dll' | Select-Object -First 1
    $remote=$child.Modules | Where-Object ModuleName -ieq 'ntdll.dll' | Select-Object -First 1
    if(!$local -or !$remote -or $local.FileName -ine $remote.FileName){
        throw 'ntdll module mismatch'
    }
    $base=[Native]::GetModuleHandle('ntdll.dll');
    $fn=[Native]::GetProcAddress($base,'NtLockFile');
    if($base -ne $local.BaseAddress -or $fn -eq [IntPtr]::Zero){
        throw 'ntdll export lookup failed'
    }
    $off=$fn.ToInt64()-$base.ToInt64();
    $remoteFn=[IntPtr]::new($remote.BaseAddress.ToInt64()+$off);
    $buf=[byte[]]::new(32);
    $n=[UIntPtr]::Zero
    if(![Native]::ReadProcessMemory($ph,$remoteFn,$buf,[UIntPtr]32,[ref]$n) -or $n.ToUInt64() -ne 32){
        throw 'ReadProcessMemory failed'
    }
    Write-Host "MODULE path=$($remote.FileName) sha256=$((Get-FileHash -LiteralPath $remote.FileName -Algorithm SHA256).Hash) localbase=$('{0:x}' -f $base.ToInt64()) remotebase=$('{0:x}' -f $remote.BaseAddress.ToInt64()) export_rva=$('{0:x}' -f $off) remote_export=$('{0:x}' -f $remoteFn.ToInt64()) bytes=$([BitConverter]::ToString($buf))"
    if([BitConverter]::ToString($buf) -ne '4C-8B-D1-B8-14-01-00-00-F6-04-25-08-03-FE-7F-01-75-03-0F-05-C3-CD-2E-C3-0F-1F-84-00-00-00-00-00'){
        throw 'actual stub differs from verified instructions'
    };
    if($buf[0] -ne 0x4c -or $buf[1] -ne 0x8b -or $buf[2] -ne 0xd1 -or $buf[3] -ne 0xb8){
        throw 'unsupported NtLockFile entry'
    }
    $positions=@();
    for($i=8;
    $i -lt 30;
    $i++){
        if($buf[$i] -eq 0x0f -and $buf[$i+1] -eq 0x05){
            $positions+= $i
        }
    }
    if($positions.Count -ne 1){
        throw 'unsupported syscall count'
    };
    $pc=$remoteFn.ToInt64()+$positions[0]+2;
    Write-Host "STUB mov_r10_rcx syscall_offset=$($positions[0]) return_pc=$('{0:x}' -f $pc)"
    $negative=[Native]::Capture($ph,$Tid);
    Write-Host "NEGATIVE $negative";
    if($negative -notmatch 'rip=([0-9a-f]+) r10=([0-9a-f]+)$'){
        throw 'negative parse'
    };
    if([Convert]::ToInt64($Matches[1],16) -eq $pc){
        throw 'negative at target PC'
    }
    [IO.File]::WriteAllText("$d/negative.ready",'ok')
    $until=[DateTime]::UtcNow.AddSeconds(10);
    while(!(Test-Path "$d/positive.go")){
        if([DateTime]::UtcNow -gt $until){
            throw 'positive go timeout'
        };
        Start-Sleep -Milliseconds 50
    }
    $positive=[Native]::Capture($ph,$Tid);
    Write-Host "POSITIVE $positive";
    if($positive -notmatch 'rip=([0-9a-f]+) r10=([0-9a-f]+)$'){
        throw 'positive parse'
    };
    if([Convert]::ToInt64($Matches[1],16) -ne $pc){
        throw 'positive PC mismatch'
    };
    if([Convert]::ToInt64($Matches[2],16) -ne [Convert]::ToInt64($RawHandle,16)){
        throw 'raw handle mismatch'
    }
    $pending=$false;
    $ok=[Native]::GetThreadIOPendingFlag($th,[ref]$pending);
    Write-Host "CORROBORATION pending_ok=$ok pending=$pending error=$([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
    Write-Host 'OBSERVER PASS';
    exit 0

} catch {
    Write-Host "OBSERVER FAILED $($_.Exception.Message)";
    exit 1
} finally {
    if($th -ne [IntPtr]::Zero){
        Write-Host "CLOSE thread=$([Native]::CloseHandle($th))"
    };
    if($ph -ne [IntPtr]::Zero){
        Write-Host "CLOSE process=$([Native]::CloseHandle($ph))"
    }
}
