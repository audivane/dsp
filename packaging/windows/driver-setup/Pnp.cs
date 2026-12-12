// SPDX-License-Identifier: AGPL-3.0-only
using System;
using System.ComponentModel;
using System.IO;
using Microsoft.Win32.SafeHandles;
using System.Runtime.InteropServices;
using System.Text;

namespace AudivaneSetup {
    public static class Pnp {
        // Native code fills these structures.
#pragma warning disable 0649
        [StructLayout(LayoutKind.Sequential)]
        struct Device {
            public uint Size;
            public Guid ClassGuid;
            public uint DevInst;
            public IntPtr Reserved;

            public static Device New() {
                return new Device { Size = (uint)Marshal.SizeOf(typeof(Device)) };
            }
        }

        [StructLayout(LayoutKind.Sequential)]
        struct CodeIntegrity {
            public uint Length;
            public uint Options;
        }

#pragma warning restore 0649

        [DllImport("ntdll.dll")]
        static extern uint NtQuerySystemInformation(int infoClass, ref CodeIntegrity result,
            uint length, IntPtr returnLength);

        [DllImport("setupapi.dll", SetLastError = true)]
        static extern IntPtr SetupDiCreateDeviceInfoList(ref Guid classGuid, IntPtr parent);
        [DllImport("setupapi.dll", SetLastError = true)]
        static extern bool SetupDiDestroyDeviceInfoList(IntPtr set);
        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool SetupDiCreateDeviceInfo(IntPtr set, string name, ref Guid classGuid,
            string description, IntPtr parent, uint flags, ref Device data);
        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool SetupDiSetDeviceRegistryProperty(IntPtr set, ref Device data,
            uint property, byte[] value, uint size);
        [DllImport("setupapi.dll", SetLastError = true)]
        static extern bool SetupDiCallClassInstaller(uint function, IntPtr set, ref Device data);
        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool SetupDiGetDeviceInstanceId(IntPtr set, ref Device data,
            StringBuilder id, uint capacity, IntPtr required);
        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool SetupDiOpenDeviceInfo(IntPtr set, string id, IntPtr parent,
            uint flags, ref Device data);
        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern IntPtr SetupDiGetClassDevsW(ref Guid classGuid, string enumerator, IntPtr parent, uint flags);
        [DllImport("setupapi.dll", SetLastError = true)]
        static extern bool SetupDiEnumDeviceInfo(IntPtr set, uint index, ref Device data);
        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool SetupDiGetDeviceRegistryPropertyW(IntPtr set, ref Device data, uint property,
            out uint type, byte[] buffer, uint size, out uint required);
        [DllImport("newdev.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool UpdateDriverForPlugAndPlayDevicesW(IntPtr parent, string hardwareId,
            string infPath, uint flags, out bool reboot);
        [DllImport("newdev.dll", SetLastError = true)]
        static extern bool DiRollbackDriver(IntPtr set, ref Device data, IntPtr parent,
            uint flags, out bool reboot);

        [DllImport("wintrust.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        static extern IntPtr CryptCATOpen(string catalog, uint flags, IntPtr provider, uint version, uint encoding);
        [DllImport("wintrust.dll")]
        static extern bool CryptCATClose(IntPtr catalog);
        [DllImport("wintrust.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        static extern bool CryptCATAdminAcquireContext2(out IntPtr context, IntPtr subsystem,
            string algorithm, IntPtr policy, uint flags);
        [DllImport("wintrust.dll", SetLastError = true)]
        static extern bool CryptCATAdminCalcHashFromFileHandle2(IntPtr context, SafeFileHandle file,
            ref uint size, [Out] byte[] hash, uint flags);
        [DllImport("wintrust.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        static extern IntPtr CryptCATGetMemberInfo(IntPtr catalog, string tag);
        [DllImport("wintrust.dll")]
        static extern bool CryptCATAdminReleaseContext(IntPtr context, uint flags);

        public static void VerifyCatalogFiles(string catalogPath, string[] paths) {
            IntPtr catalog = CryptCATOpen(catalogPath, 0, IntPtr.Zero, 0, 0);
            Check(catalog != new IntPtr(-1));
            try {
                IntPtr context;
                Check(CryptCATAdminAcquireContext2(out context, IntPtr.Zero, "SHA256", IntPtr.Zero, 0));
                try {
                    foreach (string path in paths) {
                        using (var file = File.OpenRead(path)) {
                            var hash = new byte[32];
                            uint size = (uint)hash.Length;
                            Check(CryptCATAdminCalcHashFromFileHandle2(context, file.SafeFileHandle, ref size, hash, 0));
                            string tag = BitConverter.ToString(hash, 0, (int)size).Replace("-", "");
                            if (CryptCATGetMemberInfo(catalog, tag) == IntPtr.Zero) {
                                throw new InvalidOperationException(Path.GetFileName(path)
                                    + " does not match the signed Audivane driver catalog.");
                            }
                        }
                    }
                } finally {
                    CryptCATAdminReleaseContext(context, 0);
                }
            } finally {
                CryptCATClose(catalog);
            }
        }

        static void Check(bool result) {
            if (!result) throw new Win32Exception(Marshal.GetLastWin32Error());
        }

        public static bool TestMode() {
            var info = new CodeIntegrity { Length = (uint)Marshal.SizeOf(typeof(CodeIntegrity)) };
            uint status = NtQuerySystemInformation(103, ref info, info.Length, IntPtr.Zero);
            if (status != 0) throw new InvalidOperationException("Cannot read Windows code integrity policy.");
            return (info.Options & 2) != 0;
        }

        // True when any ROOT\AudivaneDsp devnode exists, present or not.
        // Needs no administrator rights.
        public static bool DevicePresent() {
            const uint HardwareIds = 1;
            var media = new Guid("4d36e96c-e325-11ce-bfc1-08002be10318");
            IntPtr set = SetupDiGetClassDevsW(ref media, null, IntPtr.Zero, 0);
            Check(set != new IntPtr(-1));
            try {
                var device = Device.New();
                for (uint index = 0; SetupDiEnumDeviceInfo(set, index, ref device); ++index) {
                    var buffer = new byte[2048];
                    uint type, required;
                    if (!SetupDiGetDeviceRegistryPropertyW(set, ref device, HardwareIds, out type, buffer,
                            (uint)buffer.Length, out required)) continue;
                    string ids = Encoding.Unicode.GetString(buffer, 0, (int)Math.Min(required, (uint)buffer.Length));
                    foreach (string id in ids.Split('\0')) {
                        if (String.Equals(id, "ROOT\\AudivaneDsp", StringComparison.OrdinalIgnoreCase)) return true;
                    }
                }
                int error = Marshal.GetLastWin32Error();
                if (error != 259) throw new Win32Exception(error); // ERROR_NO_MORE_ITEMS
                return false;
            } finally {
                SetupDiDestroyDeviceInfoList(set);
            }
        }

        public static string Register() {
            const uint GenerateId = 1, HardwareIds = 1, RegisterDevice = 0x19;
            var media = new Guid("4d36e96c-e325-11ce-bfc1-08002be10318");
            IntPtr set = SetupDiCreateDeviceInfoList(ref media, IntPtr.Zero);
            Check(set != new IntPtr(-1));
            try {
                var device = Device.New();
                Check(SetupDiCreateDeviceInfo(set, "MEDIA", ref media, "Audivane",
                    IntPtr.Zero, GenerateId, ref device));
                var ids = Encoding.Unicode.GetBytes("ROOT\\AudivaneDsp\0\0");
                Check(SetupDiSetDeviceRegistryProperty(set, ref device, HardwareIds, ids, (uint)ids.Length));
                var id = new StringBuilder(200);
                Check(SetupDiGetDeviceInstanceId(set, ref device, id, (uint)id.Capacity, IntPtr.Zero));
                Check(SetupDiCallClassInstaller(RegisterDevice, set, ref device));
                return id.ToString();
            } finally {
                SetupDiDestroyDeviceInfoList(set);
            }
        }

        // Binds every device with this hardware ID to the INF's driver even when
        // Windows ranks another staged package higher. Returns true when Windows
        // needs a restart to finish.
        public static bool ForceUpdate(string hardwareId, string infPath) {
            const uint Force = 1, NonInteractive = 4;
            bool reboot;
            Check(UpdateDriverForPlugAndPlayDevicesW(IntPtr.Zero, hardwareId, infPath, Force | NonInteractive, out reboot));
            return reboot;
        }

        public static bool Rollback(string id) {
            const uint NoRollbackUi = 1;
            var media = new Guid("4d36e96c-e325-11ce-bfc1-08002be10318");
            IntPtr set = SetupDiCreateDeviceInfoList(ref media, IntPtr.Zero);
            Check(set != new IntPtr(-1));
            try {
                var device = Device.New();
                Check(SetupDiOpenDeviceInfo(set, id, IntPtr.Zero, 0, ref device));
                bool reboot;
                Check(DiRollbackDriver(set, ref device, IntPtr.Zero, NoRollbackUi, out reboot));
                return reboot;
            } finally {
                SetupDiDestroyDeviceInfoList(set);
            }
        }
    }
}
