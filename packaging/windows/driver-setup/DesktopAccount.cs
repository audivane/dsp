// SPDX-License-Identifier: AGPL-3.0-only
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Security.Principal;
using System.Text;

namespace AudivaneSetup {
    static class DesktopAccount {
        const uint TokenQuery = 0x0008;
        const uint TokenDuplicate = 0x0002;
        const uint TokenPrimaryRights = 0x018b; // query, assign primary, duplicate, adjust default and session
        const uint TokenAdjustPrivileges = 0x0020;
        const uint QueryProcess = 0x1000;

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        struct Start {
            public int Size;
            public string Reserved, Desktop, Title;
            public int X, Y, XSize, YSize, XCount, YCount, Fill, Flags;
            public short Show, Extra;
            public IntPtr Reserved2, Input, Output, Error;
        }

        [StructLayout(LayoutKind.Sequential, Pack = 4)]
        struct Privileges {
            public uint Count, Low;
            public int High;
            public uint Attributes;
        }

        [StructLayout(LayoutKind.Sequential)]
        struct Child {
            public IntPtr Process, Thread;
            public uint ProcessId, ThreadId;
        }

        [DllImport("user32.dll")] static extern IntPtr GetShellWindow();
        [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
        [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
        [DllImport("kernel32.dll", SetLastError = true)] static extern IntPtr OpenProcess(uint access, bool inherit, uint id);
        [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
        [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetExitCodeProcess(IntPtr process, out int code);
        [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
        [DllImport("advapi32.dll", CharSet = CharSet.Unicode, EntryPoint = "LookupPrivilegeValueW", SetLastError = true)]
        static extern bool LookupPrivilegeValue(string machine, string name, ref long value);
        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool AdjustTokenPrivileges(IntPtr token, bool disable, ref Privileges privileges,
            uint length, IntPtr previous, IntPtr used);
        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool GetTokenInformation(IntPtr token, int kind, out IntPtr value, int size, out int used);
        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool DuplicateTokenEx(IntPtr token, uint access, IntPtr security, int level, int kind, out IntPtr copy);
        [DllImport("userenv.dll", SetLastError = true)]
        static extern bool CreateEnvironmentBlock(out IntPtr block, IntPtr token, bool inherit);
        [DllImport("userenv.dll")] static extern bool DestroyEnvironmentBlock(IntPtr block);
        [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        static extern bool CreateProcessWithTokenW(IntPtr token, uint logonFlags, string application,
            StringBuilder commandLine, uint flags, IntPtr environment, string directory, ref Start start, out Child child);

        static void Check(bool success) {
            if (!success) throw new Win32Exception(Marshal.GetLastWin32Error());
        }

        static void EnableImpersonation() {
            IntPtr token;
            Check(OpenProcessToken(GetCurrentProcess(), TokenQuery | TokenAdjustPrivileges, out token));
            try {
                long luid = 0;
                Check(LookupPrivilegeValue(null, "SeImpersonatePrivilege", ref luid));
                var privilege = new Privileges {
                    Count = 1, Low = (uint)luid, High = (int)(luid >> 32), Attributes = 2,
                };
                Check(AdjustTokenPrivileges(token, false, ref privilege, 0, IntPtr.Zero, IntPtr.Zero));
                int error = Marshal.GetLastWin32Error();
                if (error != 0) throw new Win32Exception(error);
            } finally {
                CloseHandle(token);
            }
        }

        static IntPtr ShellToken(uint rights) {
            IntPtr window = GetShellWindow();
            if (window == IntPtr.Zero) return IntPtr.Zero;
            uint pid;
            GetWindowThreadProcessId(window, out pid);
            IntPtr process = OpenProcess(QueryProcess, false, pid);
            Check(process != IntPtr.Zero);
            try {
                IntPtr token;
                Check(OpenProcessToken(process, rights, out token));
                return token;
            } finally {
                CloseHandle(process);
            }
        }

        public static bool IsDifferentUser() {
            IntPtr token = ShellToken(TokenQuery);
            if (token == IntPtr.Zero) return false;
            try {
                using (var shell = new WindowsIdentity(token))
                using (var current = WindowsIdentity.GetCurrent()) {
                    return !shell.User.Equals(current.User);
                }
            } finally {
                CloseHandle(token);
            }
        }

        static IntPtr LinkedToken() {
            IntPtr self;
            Check(OpenProcessToken(GetCurrentProcess(), TokenQuery, out self));
            try {
                int used;
                IntPtr linked;
                Check(GetTokenInformation(self, 19, out linked, IntPtr.Size, out used));
                return linked;
            } finally {
                CloseHandle(self);
            }
        }

        public static int Run(string executable, string arguments, bool elevated) {
            if (!elevated) {
                using (var process = Process.Start(new ProcessStartInfo(executable, arguments) {
                    CreateNoWindow = true, UseShellExecute = false,
                })) {
                    process.WaitForExit();
                    return process.ExitCode;
                }
            }
            EnableImpersonation();
            IntPtr token = ShellToken(TokenQuery | TokenDuplicate);
            if (token == IntPtr.Zero) token = LinkedToken();
            try {
                using (var target = new WindowsIdentity(token))
                using (var current = WindowsIdentity.GetCurrent()) {
                    if (!target.User.Equals(current.User)
                        || new WindowsPrincipal(target).IsInRole(WindowsBuiltInRole.Administrator)) {
                        throw new InvalidOperationException("Start Audivane setup as the intended Windows user.");
                    }
                }
                IntPtr primary;
                Check(DuplicateTokenEx(token, TokenPrimaryRights, IntPtr.Zero, 0, 1, out primary));
                try {
                    IntPtr environment;
                    Check(CreateEnvironmentBlock(out environment, primary, false));
                    try {
                        const uint CreateUnicodeEnvironment = 0x400, CreateNoWindow = 0x08000000;
                        var start = new Start { Size = Marshal.SizeOf(typeof(Start)) };
                        var command = new StringBuilder("\"" + executable + "\" " + arguments);
                        Child child;
                        Check(CreateProcessWithTokenW(primary, 0, executable, command,
                            CreateUnicodeEnvironment | CreateNoWindow, environment,
                            Environment.SystemDirectory, ref start, out child));
                        CloseHandle(child.Thread);
                        try {
                            WaitForSingleObject(child.Process, 0xffffffff);
                            int exit;
                            Check(GetExitCodeProcess(child.Process, out exit));
                            return exit;
                        } finally {
                            CloseHandle(child.Process);
                        }
                    } finally {
                        DestroyEnvironmentBlock(environment);
                    }
                } finally {
                    CloseHandle(primary);
                }
            } finally {
                CloseHandle(token);
            }
        }
    }
}
