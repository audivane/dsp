# Audivane DSP virtual audio driver: name the driver's endpoints.
# MS-PL, see LICENSE. Run elevated.
#
#   .\scripts\endpoint-names.ps1 -InstanceId <devnode> [-TimeoutS 30] [-WhatIf]
#
# Windows names a new render endpoint after its form factor and the
# device, so both endpoints appear as "Speakers (Audivane)". This renames
# them "DSP" and "Direct" the way Sound settings renames an endpoint: it
# sets the endpoint's PKEY_Device_DeviceDesc through the audio policy
# service. Windows then shows "DSP (Audivane)" and "Direct (Audivane)".
#
# Each endpoint is found by its KS filter interface, which ends in the
# circuit name (\audivanedsp or \audivanedirect) and must belong to the
# specified devnode. Ambiguous matches are skipped. Only an endpoint that
# still has Windows' default name (the localized "Speakers") is renamed,
# so a name the user chose survives driver updates: Windows carries an
# endpoint's name over to the endpoint that replaces it on an update.
# A custom name equal to the default is indistinguishable from the default.
#
# install.ps1 runs this after installing or updating the driver, and the
# real installer must do the same. Windows creates the endpoints a moment
# after the device starts, so it waits up to -TimeoutS for both.
#
# Exit code: 0 both endpoints named (or kept the user's name), 1 failed.

[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)][ValidateNotNullOrEmpty()][string]$InstanceId,
    [int]$TimeoutS = 30
)

$ErrorActionPreference = 'Stop'

# Circuit (KS filter reference string) to endpoint name.
$Names = [ordered]@{ audivanedsp = 'DSP'; audivanedirect = 'Direct' }

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

namespace AudivaneSetup {
    [StructLayout(LayoutKind.Sequential)]
    public struct PropertyKey {
        public Guid Fmtid; public int Pid;
        public PropertyKey(string fmtid, int pid) { Fmtid = new Guid(fmtid); Pid = pid; }
    }

    // PROPVARIANT, for the string values used here.
    [StructLayout(LayoutKind.Explicit, Size = 24)]
    public struct PropVariant {
        [FieldOffset(0)] public ushort Vt;
        [FieldOffset(8)] public IntPtr Pointer;
    }

    [ComImport, Guid("886d8eeb-8cf2-4446-8d02-cdba1dbdcf99"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPropertyStore {
        [PreserveSig] int GetCount(out int count);
        [PreserveSig] int GetAt(int index, out PropertyKey key);
        [PreserveSig] int GetValue(ref PropertyKey key, out PropVariant value);
    }

    [ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDevice {
        [PreserveSig] int Activate(ref Guid iid, int clsCtx, IntPtr activationParams, [MarshalAs(UnmanagedType.IUnknown)] out object o);
        [PreserveSig] int OpenPropertyStore(int access, out IPropertyStore store);
        [PreserveSig] int GetId([MarshalAs(UnmanagedType.LPWStr)] out string id);
        [PreserveSig] int GetState(out int state);
    }

    [ComImport, Guid("0BD7A1BE-7A1A-44DB-8397-CC5392387B5E"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDeviceCollection {
        [PreserveSig] int GetCount(out int count);
        [PreserveSig] int Item(int index, out IMMDevice device);
    }

    [ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IMMDeviceEnumerator {
        [PreserveSig] int EnumAudioEndpoints(int dataFlow, int stateMask, out IMMDeviceCollection devices);
    }

    [ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")]
    class MMDeviceEnumerator { }

    // IPolicyConfig (undocumented, stable since Windows 7): the methods up
    // to SetPropertyValue, in vtable order.
    [ComImport, Guid("f8679f50-850a-41cf-9c72-430f290290c8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    interface IPolicyConfig {
        [PreserveSig] int GetMixFormat(string id, IntPtr format);
        [PreserveSig] int GetDeviceFormat(string id, int defaultFormat, IntPtr format);
        [PreserveSig] int ResetDeviceFormat(string id);
        [PreserveSig] int SetDeviceFormat(string id, IntPtr endpointFormat, IntPtr mixFormat);
        [PreserveSig] int GetProcessingPeriod(string id, int defaultPeriod, IntPtr period, IntPtr minPeriod);
        [PreserveSig] int SetProcessingPeriod(string id, IntPtr period);
        [PreserveSig] int GetShareMode(string id, IntPtr mode);
        [PreserveSig] int SetShareMode(string id, IntPtr mode);
        [PreserveSig] int GetPropertyValue([MarshalAs(UnmanagedType.LPWStr)] string id, int fxStore, ref PropertyKey key, out PropVariant value);
        [PreserveSig] int SetPropertyValue([MarshalAs(UnmanagedType.LPWStr)] string id, int fxStore, ref PropertyKey key, ref PropVariant value);
    }

    [ComImport, Guid("870af99c-171d-4f9e-af0d-e63df40c2bc9")]
    class PolicyConfigClient { }

    public class Endpoint {
        public string Id; public string Filter; public string Description;
    }

    // SP_DEVICE_INTERFACE_DATA and SP_DEVINFO_DATA have the same layout.
    [StructLayout(LayoutKind.Sequential)]
    struct DeviceInfo {
        public uint Size;
        public Guid ClassGuid;
        public uint FlagsOrDevInst;
        public IntPtr Reserved;
    }

    public static class Endpoints {
        const ushort VT_LPWSTR = 31;
        const int eRender = 0;
        const int StateAllButNotPresent = 0x1 | 0x2 | 0x8;  // active, disabled, unplugged
        static PropertyKey DeviceDesc = new PropertyKey("a45c254e-df1c-4efd-8020-67d146a850e0", 2);
        // The endpoint's KS filter interface (undocumented, stable).
        static PropertyKey FilterPath = new PropertyKey("233164c8-1b2c-4c7d-bc68-b671687a2567", 1);

        [DllImport("ole32.dll")] static extern int PropVariantClear(ref PropVariant pv);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern IntPtr LoadLibraryExW(string path, IntPtr h, uint flags);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int LoadStringW(IntPtr h, uint id, StringBuilder buffer, int length);

        [DllImport("setupapi.dll")] static extern IntPtr SetupDiCreateDeviceInfoList(IntPtr classGuid, IntPtr parent);
        [DllImport("setupapi.dll")] static extern bool SetupDiDestroyDeviceInfoList(IntPtr set);
        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        static extern bool SetupDiOpenDeviceInterfaceW(IntPtr set, string path, uint flags, ref DeviceInfo iface);
        [DllImport("setupapi.dll", SetLastError = true, ExactSpelling = true)]
        static extern bool SetupDiGetDeviceInterfaceDetailW(IntPtr set, ref DeviceInfo iface,
            IntPtr detail, uint detailSize, IntPtr requiredSize, ref DeviceInfo device);
        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        static extern bool SetupDiGetDeviceInstanceIdW(IntPtr set, ref DeviceInfo device,
            StringBuilder id, uint size, IntPtr requiredSize);

        public static string InterfaceInstanceId(string path) {
            const int ErrorInsufficientBuffer = 122;
            const int MaxDeviceIdLength = 200;
            // The MMDevice property can prefix the Win32 interface path
            // with its connector index (for example, "{2}.").
            var prefix = System.Text.RegularExpressions.Regex.Match(path, @"^\{\d+\}\.(?=\\\\\?\\)");
            path = path.Substring(prefix.Length);
            IntPtr set = SetupDiCreateDeviceInfoList(IntPtr.Zero, IntPtr.Zero);
            if (set == new IntPtr(-1)) return null;
            try {
                var iface = new DeviceInfo { Size = (uint)Marshal.SizeOf(typeof(DeviceInfo)) };
                if (!SetupDiOpenDeviceInterfaceW(set, path, 0, ref iface)) return null;
                var device = new DeviceInfo { Size = iface.Size };
                // With no detail buffer, SetupAPI fills device info and
                // returns ERROR_INSUFFICIENT_BUFFER for the omitted path.
                if (SetupDiGetDeviceInterfaceDetailW(set, ref iface, IntPtr.Zero, 0, IntPtr.Zero, ref device) ||
                    Marshal.GetLastWin32Error() != ErrorInsufficientBuffer) return null;
                var id = new StringBuilder(MaxDeviceIdLength);
                return SetupDiGetDeviceInstanceIdW(set, ref device, id, MaxDeviceIdLength, IntPtr.Zero)
                    ? id.ToString() : null;
            }
            finally { SetupDiDestroyDeviceInfoList(set); }
        }

        static string GetString(IPropertyStore store, PropertyKey key) {
            PropVariant v;
            int hr = store.GetValue(ref key, out v);
            try { return hr >= 0 && v.Vt == VT_LPWSTR ? Marshal.PtrToStringUni(v.Pointer) : null; }
            finally { PropVariantClear(ref v); }
        }

        public static Endpoint[] Render() {
            var enumerator = (IMMDeviceEnumerator)new MMDeviceEnumerator();
            IMMDeviceCollection devices;
            Marshal.ThrowExceptionForHR(enumerator.EnumAudioEndpoints(eRender, StateAllButNotPresent, out devices));
            int count;
            Marshal.ThrowExceptionForHR(devices.GetCount(out count));
            var result = new List<Endpoint>();
            for (int i = 0; i < count; ++i) {
                IMMDevice device;
                if (devices.Item(i, out device) < 0 || device == null) continue;
                var e = new Endpoint();
                IPropertyStore store;
                if (device.GetId(out e.Id) < 0 || String.IsNullOrEmpty(e.Id) ||
                    device.OpenPropertyStore(0 /* STGM_READ */, out store) < 0 || store == null) continue;
                e.Filter = GetString(store, FilterPath);
                if (String.IsNullOrEmpty(e.Filter)) continue;
                e.Description = GetString(store, DeviceDesc);
                result.Add(e);
            }
            return result.ToArray();
        }

        // Windows' default name for a speaker endpoint, in the UI language
        // (string 102 of AudioEndpointBuilder.dll), or null.
        public static string DefaultSpeakersName() {
            IntPtr module = LoadLibraryExW("AudioEndpointBuilder.dll", IntPtr.Zero, 0x22 /* datafile, image resource */);
            if (module == IntPtr.Zero) return null;
            var buffer = new StringBuilder(256);
            return LoadStringW(module, 102, buffer, buffer.Capacity) > 0 ? buffer.ToString() : null;
        }

        public static void SetDescription(string id, string name) {
            var policy = (IPolicyConfig)new PolicyConfigClient();
            var key = DeviceDesc;
            var v = new PropVariant { Vt = VT_LPWSTR, Pointer = Marshal.StringToCoTaskMemUni(name) };
            try { Marshal.ThrowExceptionForHR(policy.SetPropertyValue(id, 0, ref key, ref v)); }
            finally { PropVariantClear(ref v); }
        }
    }
}
'@

function Find-Endpoints {
    $matchesByCircuit = @{}
    foreach ($e in [AudivaneSetup.Endpoints]::Render()) {
        foreach ($circuit in $Names.Keys) {
            if ($e.Filter.EndsWith("\$circuit", [StringComparison]::OrdinalIgnoreCase) -and
                [AudivaneSetup.Endpoints]::InterfaceInstanceId($e.Filter) -ieq $InstanceId) {
                $matchesByCircuit[$circuit] += @($e)
            }
        }
    }
    $matchesByCircuit
}

try {
    $defaults = @('Speakers', [AudivaneSetup.Endpoints]::DefaultSpeakersName()) | Where-Object { $_ } | Select-Object -Unique
    $deadline = (Get-Date).AddSeconds($TimeoutS)
    while ($true) {
        $found = Find-Endpoints
        $complete = @($Names.Keys | Where-Object {
            $found[$_].Count -eq 1 -and $found[$_][0].Description
        }).Count -eq $Names.Count
        if ($complete -or (Get-Date) -ge $deadline) { break }
        Start-Sleep -Milliseconds 500
    }

    $failed = $false
    foreach ($circuit in $Names.Keys) {
        $candidates = $found[$circuit]
        $name = $Names[$circuit]
        if ($candidates.Count -gt 1) {
            Write-Warning "Multiple endpoints match $circuit on $InstanceId. Skipping the rename."
            $failed = $true
            continue
        }
        $e = $candidates | Select-Object -First 1
        if (-not $e.Description) {
            Write-Warning "No readable endpoint for $circuit on $InstanceId after $TimeoutS s."
            $failed = $true
        } elseif ($e.Description -ceq $name) {
            Write-Host "$circuit`: already named $name"
        } elseif ($defaults -notcontains $e.Description) {
            Write-Host "$circuit`: keeping the name `"$($e.Description)`""
        } elseif ($PSCmdlet.ShouldProcess("$circuit endpoint $($e.Id)", "rename `"$($e.Description)`" to `"$name`"")) {
            $current = (Find-Endpoints)[$circuit]
            if ($current.Count -ne 1 -or $current[0].Id -ine $e.Id -or -not $current[0].Description) {
                Write-Warning "The match for $circuit changed before the rename. Skipping the rename."
                $failed = $true
            } elseif ($defaults -notcontains $current[0].Description) {
                Write-Host "$circuit`: keeping the name `"$($current[0].Description)`""
            } else {
                [AudivaneSetup.Endpoints]::SetDescription($e.Id, $name)
                Write-Host "$circuit`: renamed `"$($current[0].Description)`" to $name"
            }
        }
    }
    if ($failed) { exit 1 }
} catch {
    Write-Warning "Naming the endpoints failed: $_"
    exit 1
}
exit 0
