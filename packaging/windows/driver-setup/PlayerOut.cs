// SPDX-License-Identifier: AGPL-3.0-only
using System;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Principal;
using Microsoft.Win32;

namespace AudivaneSetup {
    // The player outputs (both versions): an in-process DLL with the
    // "Audivane DSP" and "Audivane Direct" playback drivers that players list.
    // Registration is machine-wide (players read HKLM), so it runs elevated.
    // The DLL lives in a folder only administrators can write: a DLL that
    // users could replace would load into elevated players.
    static class PlayerOut {
        const string Resource = "audivane-player-out.dll";
        const string FileName = "audivane-player-out.dll";
        // Setup's record of what it registered; unregister removes these.
        const string RecordKey = @"SOFTWARE\Audivane\PlayerOut";
        // The driver list players read (the key name is fixed by the
        // driver interface).
        const string DriverListKey = @"SOFTWARE\ASIO";

        // Keep in step with crates/win-player-out-contract (DRIVERS).
        static readonly string[,] Drivers = {
            { "Audivane DSP", "{C53B0C41-C2D5-4E36-B4FE-A63141BE697C}" },
            { "Audivane Direct", "{DCB532FE-5831-47DE-94CD-B0A9855304CC}" },
        };

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool MoveFileEx(string from, string to, int flags);
        const int DelayUntilReboot = 4;

        static SecurityIdentifier Sid(WellKnownSidType type) {
            return new SecurityIdentifier(type, null);
        }

        static RegistryKey Machine() {
            return RegistryKey.OpenBaseKey(RegistryHive.LocalMachine, RegistryView.Registry64);
        }

        static string Folder() {
            return Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles),
                "Audivane", "player-out");
        }

        // Administrators and SYSTEM write, users read and run.
        static void Protect(string folder) {
            var security = new DirectorySecurity();
            security.SetAccessRuleProtection(true, false);
            security.SetOwner(Sid(WellKnownSidType.BuiltinAdministratorsSid));
            var inherit = InheritanceFlags.ContainerInherit | InheritanceFlags.ObjectInherit;
            foreach (var type in new[] { WellKnownSidType.LocalSystemSid, WellKnownSidType.BuiltinAdministratorsSid }) {
                security.AddAccessRule(new FileSystemAccessRule(Sid(type), FileSystemRights.FullControl,
                    inherit, PropagationFlags.None, AccessControlType.Allow));
            }
            security.AddAccessRule(new FileSystemAccessRule(Sid(WellKnownSidType.BuiltinUsersSid),
                FileSystemRights.ReadAndExecute, inherit, PropagationFlags.None, AccessControlType.Allow));
            var parent = Path.GetDirectoryName(folder);
            foreach (var dir in new[] { parent, folder }) {
                var info = Directory.Exists(dir) ? new DirectoryInfo(dir) : Directory.CreateDirectory(dir, security);
                if ((info.Attributes & FileAttributes.ReparsePoint) != 0) {
                    throw new InvalidOperationException("The Audivane program folder is a reparse point.");
                }
                info.SetAccessControl(security);
            }
        }

        // A DLL a player still has loaded cannot be replaced or deleted: move
        // it aside and delete it now or at the next restart.
        // Removes `path`; false when a loaded copy waits for the restart.
        static bool Retire(string path) {
            if (!File.Exists(path)) return true;
            try {
                File.Delete(path);
                return true;
            } catch (UnauthorizedAccessException) {
            } catch (IOException) {
            }
            string aside = path + "." + Guid.NewGuid().ToString("N") + ".old";
            File.Move(path, aside);
            try {
                File.Delete(aside);
                return true;
            } catch (Exception) {
                MoveFileEx(aside, null, DelayUntilReboot);
                Console.WriteLine("A player still uses the old player output driver; Windows removes it at the next restart.");
                return false;
            }
        }

        public static bool Registered() {
            using (var machine = Machine())
            using (var record = machine.OpenSubKey(RecordKey)) {
                if (record != null) return true;
            }
            using (var machine = Machine()) {
                for (int i = 0; i < Drivers.GetLength(0); ++i) {
                    using (var key = machine.OpenSubKey(@"SOFTWARE\Classes\CLSID\" + Drivers[i, 1])) {
                        if (key != null) return true;
                    }
                }
            }
            return false;
        }

        public static void Register() {
            string folder = Folder();
            Protect(folder);
            string path = Path.Combine(folder, FileName);
            string staged = path + "." + Guid.NewGuid().ToString("N") + ".new";
            using (var input = Assembly.GetExecutingAssembly().GetManifestResourceStream(Resource))
            using (var output = new FileStream(staged, FileMode.CreateNew, FileAccess.Write, FileShare.None)) {
                if (input == null) throw new InvalidOperationException("Missing installer resource " + Resource);
                input.CopyTo(output);
            }
            Retire(path);
            File.Move(staged, path);

            using (var machine = Machine()) {
                using (var record = machine.CreateSubKey(RecordKey)) {
                    record.SetValue("Path", path, RegistryValueKind.String);
                }
                for (int i = 0; i < Drivers.GetLength(0); ++i) {
                    string name = Drivers[i, 0], clsid = Drivers[i, 1];
                    using (var key = machine.CreateSubKey(@"SOFTWARE\Classes\CLSID\" + clsid)) {
                        key.SetValue("", name, RegistryValueKind.String);
                        using (var server = key.CreateSubKey("InprocServer32")) {
                            server.SetValue("", path, RegistryValueKind.String);
                            server.SetValue("ThreadingModel", "Apartment", RegistryValueKind.String);
                        }
                    }
                    using (var key = machine.CreateSubKey(DriverListKey + @"\" + name)) {
                        key.SetValue("CLSID", clsid, RegistryValueKind.String);
                        key.SetValue("Description", name, RegistryValueKind.String);
                    }
                }
            }
            Console.WriteLine("Registered the Audivane DSP and Audivane Direct player outputs.");
        }

        public static void Unregister() {
            bool had = Registered();
            using (var machine = Machine()) {
                for (int i = 0; i < Drivers.GetLength(0); ++i) {
                    string name = Drivers[i, 0], clsid = Drivers[i, 1];
                    string listed = DriverListKey + @"\" + name;
                    using (var key = machine.OpenSubKey(listed)) {
                        // Only our own entry: another product could use the name.
                        if (key != null && clsid.Equals(key.GetValue("CLSID") as string, StringComparison.OrdinalIgnoreCase)) {
                            key.Close();
                            machine.DeleteSubKeyTree(listed, false);
                        }
                    }
                    machine.DeleteSubKeyTree(@"SOFTWARE\Classes\CLSID\" + clsid, false);
                }
                using (var list = machine.OpenSubKey(DriverListKey)) {
                    if (list != null && list.SubKeyCount == 0 && list.ValueCount == 0) {
                        list.Close();
                        machine.DeleteSubKey(DriverListKey, false);
                    }
                }
                machine.DeleteSubKeyTree(RecordKey, false);
                using (var audivane = machine.OpenSubKey(@"SOFTWARE\Audivane")) {
                    if (audivane != null && audivane.SubKeyCount == 0 && audivane.ValueCount == 0) {
                        audivane.Close();
                        machine.DeleteSubKey(@"SOFTWARE\Audivane", false);
                    }
                }
            }
            string folder = Folder();
            if (Directory.Exists(folder)) {
                bool gone = Retire(Path.Combine(folder, FileName));
                foreach (var dir in new[] { folder, Path.GetDirectoryName(folder) }) {
                    try {
                        if (Directory.GetFileSystemEntries(dir).Length == 0) {
                            Directory.Delete(dir);
                        } else if (!gone) {
                            // After the retired DLL; Windows skips a folder that is not empty then.
                            MoveFileEx(dir, null, DelayUntilReboot);
                        }
                    } catch (IOException) {
                    }
                }
            }
            if (had) Console.WriteLine("Removed the Audivane DSP and Audivane Direct player outputs.");
        }
    }
}
