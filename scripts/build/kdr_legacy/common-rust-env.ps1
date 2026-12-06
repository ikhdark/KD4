# KDR direct compiler environment; cache/lane policy belongs to the selected source checkout.
function Set-CodexRustDirectCompilerEnvironment {
    foreach ($name in @("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER")) {
        $value = [Environment]::GetEnvironmentVariable($name, "Process")
        if ($null -eq $value) {
            $value = [Environment]::GetEnvironmentVariable("CARGO_BUILD_$name", "Process")
        }
        if ($null -eq $value -or [IO.Path]::GetFileNameWithoutExtension($value) -ieq "sccache") {
            # An empty override also disables Cargo's configured wrapper.
            if ($PSVersionTable.PSVersion -ge [version]"7.5") {
                Set-Item -Path "Env:$name" -Value ""
            }
            elseif ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) {
                # Older PowerShell/.NET setters delete empty variables. Use the
                # native process environment so Cargo inherits a real reset.
                if (-not ("CodexRust.NativeEnvironment" -as [type])) {
                    Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
namespace CodexRust {
    public static class NativeEnvironment {
        [DllImport("kernel32.dll", EntryPoint = "SetEnvironmentVariableW", CharSet = CharSet.Unicode, SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        public static extern bool Set(string name, string value);
    }
}
'@
                }
                if (-not [CodexRust.NativeEnvironment]::Set($name, "")) {
                    throw [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error())
                }
            }
            else {
                throw "Direct compiler wrapper resets require PowerShell 7.5+ on this platform."
            }
        }
    }
}

