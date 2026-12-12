// SPDX-License-Identifier: AGPL-3.0-only
using System;
using System.Diagnostics;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;
using System.Threading;
using System.Windows.Forms;
using Microsoft.Win32;

namespace AudivaneSetup {
    static class Bootstrap {
        const string MachineKey = @"SOFTWARE\Audivane\DriverSetup";
        const int Reboot = 3010;
        const int Failed = 1;

        static readonly string[] Payload = {
            "Machine.ps1", "Pnp.cs", "common.ps1", "Endpoints.cs", "endpoint-names.ps1",
            "AudivaneDsp.inf", "AudivaneDsp.sys", "AudivaneDsp.cat", "signing-mode.txt",
        };
        // Only test builds carry the public certificate that signs their catalog.
        // Local builds carry an unsigned catalog that the elevated step signs.
        const string TestCertificate = "test-signing.cer";

        static SecurityIdentifier Group(WellKnownSidType type) {
            return new SecurityIdentifier(type, null);
        }

        static bool Elevated() {
            using (var identity = WindowsIdentity.GetCurrent()) {
                return new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator);
            }
        }

        static bool TrustedOwner(SecurityIdentifier owner) {
            return owner.Equals(Group(WellKnownSidType.LocalSystemSid))
                || owner.Equals(Group(WellKnownSidType.BuiltinAdministratorsSid));
        }

        static string MachineDirectory() {
            var root = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles),
                                    "Audivane Driver Setup");
            var security = new DirectorySecurity();
            security.SetAccessRuleProtection(true, false);
            security.SetOwner(Group(WellKnownSidType.BuiltinAdministratorsSid));
            foreach (var type in new[] { WellKnownSidType.LocalSystemSid, WellKnownSidType.BuiltinAdministratorsSid }) {
                security.AddAccessRule(new FileSystemAccessRule(Group(type), FileSystemRights.FullControl,
                    InheritanceFlags.ContainerInherit | InheritanceFlags.ObjectInherit,
                    PropagationFlags.None, AccessControlType.Allow));
            }

            var directory = Directory.CreateDirectory(root, security);
            if ((directory.Attributes & FileAttributes.ReparsePoint) != 0) {
                throw new InvalidOperationException("The driver setup directory is a reparse point.");
            }
            var actual = directory.GetAccessControl(AccessControlSections.Owner | AccessControlSections.Access);
            if (!TrustedOwner((SecurityIdentifier)actual.GetOwner(typeof(SecurityIdentifier)))) {
                throw new InvalidOperationException("The driver setup directory has an unexpected owner.");
            }
            foreach (FileSystemAccessRule rule in actual.GetAccessRules(true, true, typeof(SecurityIdentifier))) {
                if (rule.AccessControlType == AccessControlType.Allow &&
                    !TrustedOwner((SecurityIdentifier)rule.IdentityReference)) {
                    throw new InvalidOperationException("The driver setup directory has unexpected access rules.");
                }
            }
            return root;
        }

        static void Extract(string directory) {
            var names = new System.Collections.Generic.List<string>(Payload);
            if (SigningMode() == "test") names.Add(TestCertificate);
            foreach (var name in names) {
                string path = Path.Combine(directory, name);
                using (var input = Assembly.GetExecutingAssembly().GetManifestResourceStream(name))
                using (var output = new FileStream(path, FileMode.CreateNew, FileAccess.Write, FileShare.None)) {
                    if (input == null) throw new InvalidOperationException("Missing installer resource " + name);
                    input.CopyTo(output);
                }
            }
        }

        static string SigningMode() {
            using (var input = Assembly.GetExecutingAssembly().GetManifestResourceStream("signing-mode.txt")) {
                if (input == null) throw new InvalidOperationException("Missing installer resource signing-mode.txt");
                using (var reader = new StreamReader(input)) {
                    string mode = reader.ReadToEnd().Trim();
                    if (mode != "test" && mode != "local" && mode != "release") throw new InvalidOperationException("Unknown driver signing mode.");
                    return mode;
                }
            }
        }

        static bool SecureBoot() {
            using (var machine = RegistryKey.OpenBaseKey(RegistryHive.LocalMachine, RegistryView.Registry64))
            using (var key = machine.OpenSubKey(@"SYSTEM\CurrentControlSet\Control\SecureBoot\State")) {
                return key != null && (key.GetValue("UEFISecureBootEnabled") as int? ?? 0) != 0;
            }
        }

        // Unelevated tier choice before the administrator prompt and before setup
        // stops the engine. Writes the tier ("full", "full-release" or "limited")
        // on the first line and an optional note for the installer log after it.
        // The elevated step repeats the Test Mode check before it installs a
        // test-signed driver.
        static int Preflight(bool forceLimited) {
            bool release = SigningMode() == "release";
            if (forceLimited) {
                Console.Write("limited\r\nSetup installs Player mode, as /TIER=limited asks: 64-bit players"
                    + " play to Audivane through its Audivane DSP or Audivane Direct output."
                    + " Run setup again without it for System-wide mode.");
                return 0;
            }
            bool testMode = Pnp.TestMode();
            if (release) {
                Console.Write("full-release");
                if (testMode) {
                    Console.Write("\r\nThis Audivane driver is signed by Microsoft, so Windows Test Mode is no longer"
                        + " needed for Audivane. Setup leaves it unchanged.");
                }
                return 0;
            }
            if (testMode) {
                Console.Write("full");
                return 0;
            }

            var text = new StringBuilder();
            text.Append("limited\r\nWindows Test Mode is off, so setup installs Player mode: Audivane"
                + " plays to your DAC from 64-bit players that offer the Audivane DSP or Audivane Direct output."
                + " Windows sounds and other apps keep using your normal Windows output.\r\n\r\n"
                + "Optional System-wide mode adds Windows sound outputs and per-app routing. It needs the"
                + " Audivane test driver, which this build can only install in Windows Test Mode. Test Mode"
                + " lowers Windows driver protection; Player mode does not need it.\r\n\r\n"
                + "To get System-wide mode:\r\n");
            int step = 1;
            if (SecureBoot()) {
                text.Append(step++ + ". Turn off Secure Boot in the PC's firmware (UEFI) settings. It is on now.\r\n");
            }
            text.Append(step++ + ". In an administrator Command Prompt, run: bcdedit /set testsigning on\r\n");
            text.Append(step + ". Restart Windows, then run this setup again.\r\n\r\n");
            text.Append("If BitLocker is on, keep its recovery key at hand for the restart.");
            Console.Write(text.ToString());
            return 0;
        }

        // For a limited install: exit 0 when a driver or setup's record of one
        // exists, so there is something to remove; 2 when there is nothing; 3
        // when an earlier removal already waits for a restart.
        static int DriverPresent() {
            using (var machine = RegistryKey.OpenBaseKey(RegistryHive.LocalMachine, RegistryView.Registry64))
            using (var key = machine.OpenSubKey(MachineKey)) {
                if (key != null) {
                    return "pending".Equals(key.GetValue("State")) && "remove".Equals(key.GetValue("Operation")) ? 3 : 0;
                }
            }
            return Pnp.DevicePresent() ? 0 : 2;
        }

        static void RemoveEmpty(string directory) {
            try {
                Directory.Delete(directory);
            } catch (IOException) {
                // A pending transaction or another invocation still uses the directory.
            }
        }

        // One elevated step per setup run. "install" installs the driver and
        // registers the player outputs (a failure there is only a warning: the
        // Windows outputs work without them); "limited" removes a driver if
        // present and registers the player outputs; "remove" removes both.
        static int Apply(string operation, string owner, string request, bool quiet) {
            if (!Elevated()) throw new InvalidOperationException("The driver setup requires administrator access.");
            int status = 0;
            string message = "";
            try {
                if (operation == "remove") PlayerOut.Unregister();
                int present = DriverPresent();
                if (operation == "install" || present == 0) {
                    status = RunMachine(operation == "install" ? "install" : "remove", owner, request, out message);
                }
                if (status == 0 || status == Reboot) {
                    if (operation == "limited") PlayerOut.Register();
                    if (operation == "install") {
                        try {
                            PlayerOut.Register();
                        } catch (Exception error) {
                            Console.WriteLine("Warning: could not set up the Audivane DSP and Audivane Direct player outputs: " + error.Message);
                        }
                    }
                }
            } catch (Exception error) {
                message = (message + Environment.NewLine + error.Message).Trim();
                status = Failed;
            }
            if (status != 0 && status != Reboot) {
                Console.Error.WriteLine(message);
                if (!quiet) MessageBox.Show(message, "Audivane setup", MessageBoxButtons.OK, MessageBoxIcon.Error);
            }
            return status;
        }

        static int RunMachine(string operation, string owner, string request, out string message) {
            string root = MachineDirectory();
            string directory = Path.Combine(root, request);
            if (Directory.Exists(directory)) throw new InvalidOperationException("This setup request already exists.");
            Directory.CreateDirectory(directory);
            int status;
            try {
                Extract(directory);
                string powershell = Path.Combine(Environment.SystemDirectory, @"WindowsPowerShell\v1.0\powershell.exe");
                var start = new ProcessStartInfo(powershell,
                    "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"" +
                    Path.Combine(directory, "Machine.ps1") + "\" -Action " + operation + " -Owner " + owner)
                {
                    WorkingDirectory = directory,
                    UseShellExecute = false,
                    CreateNoWindow = true,
                    RedirectStandardOutput = true,
                    RedirectStandardError = true
                };
                using (var child = Process.Start(start)) {
                    var errors = child.StandardError.ReadToEndAsync();
                    message = child.StandardOutput.ReadToEnd();
                    child.WaitForExit();
                    message = (message + errors.GetAwaiter().GetResult()).Trim();
                    status = child.ExitCode;
                }
            } finally {
                // The startup task owns this directory until the journal is resolved.
                if (!File.Exists(Path.Combine(directory, "resume.json"))) {
                    Directory.Delete(directory, true);
                    RemoveEmpty(root);
                }
            }
            return status;
        }

        static int ApplyAsCurrentUser(string operation, string request, bool quiet) {
            using (var identity = WindowsIdentity.GetCurrent()) {
                return Apply(operation, identity.User.Value, request, quiet);
            }
        }

        static int WaitForBoot(string request) {
            string owner;
            using (var identity = WindowsIdentity.GetCurrent()) owner = identity.User.Value;
            var hashes = new string[3];
            var members = new[] { "AudivaneDsp.inf", "AudivaneDsp.sys", "AudivaneDsp.cat" };
            using (var sha = SHA256.Create()) {
                for (int i = 0; i < members.Length; ++i) {
                    using (var member = Assembly.GetExecutingAssembly().GetManifestResourceStream(members[i])) {
                        hashes[i] = BitConverter.ToString(sha.ComputeHash(member)).Replace("-", "");
                    }
                }
            }
            string expected = String.Join(":", hashes);
            using (var machine = RegistryKey.OpenBaseKey(RegistryHive.LocalMachine, RegistryView.Registry64)) {
                for (int seconds = 0; seconds < 45; ++seconds) {
                    using (var key = machine.OpenSubKey(MachineKey)) {
                        if (key == null || !request.Equals(key.GetValue("Request"))) return Failed;
                        string state = key.GetValue("State") as string;
                        if (state == "ready") {
                            return owner.Equals(key.GetValue("Owner"))
                                && expected.Equals(key.GetValue("PackageHash")) ? 0 : Failed;
                        }
                        if (state != "pending") {
                            Console.Error.WriteLine(key.GetValue("Reason") as string);
                            return Failed;
                        }
                    }
                    Thread.Sleep(1000);
                }
            }
            return Reboot;
        }

        static string Request(string value) {
            return Guid.ParseExact(value, "N").ToString("N");
        }

        static string Operation(string value) {
            if (value != "install" && value != "remove" && value != "limited") {
                throw new ArgumentException("Unknown driver operation.");
            }
            return value;
        }

        // Elevated: register or remove the player outputs alone.
        static int PlayerOutVerb(string action) {
            if (!Elevated()) throw new InvalidOperationException("Player output registration requires administrator access.");
            if (action == "register") PlayerOut.Register();
            else if (action == "unregister") PlayerOut.Unregister();
            else throw new ArgumentException("Unknown player output operation.");
            return 0;
        }

        [STAThread]
        static int Main(string[] args) {
            bool quiet = args.Length > 0 && args[args.Length - 1] == "quiet";
            try {
                switch (args[0]) {
                    case "desktop-account": return Elevated() && DesktopAccount.IsDifferentUser() ? 10 : 0;
                    case "preflight": return Preflight(args.Length > 1 && args[1] == "limited");
                    case "driver-present": return DriverPresent();
                    case "player-out-present": return PlayerOut.Registered() ? 0 : 2;
                    case "player-out": return PlayerOutVerb(args[1]);
                    case "request": Console.Write(Guid.NewGuid().ToString("N")); return 0;
                    case "validate-request": Console.Write(Request(args[1])); return 0;
                    case "launch": return ApplyAsCurrentUser(Operation(args[1]), Request(args[2]), quiet);
                    case "apply":
                        return Apply(Operation(args[1]), new SecurityIdentifier(args[2]).Value, Request(args[3]), quiet);
                    case "wait": return WaitForBoot(Request(args[1]));
                    case "user-routes":
                        if (args[1] == "default-dsp") {
                            return DesktopAccount.Run(Assembly.GetExecutingAssembly().Location,
                                "default-dsp \"" + args[2] + "\"", Elevated());
                        }
                        if (args[1] == "save-intent" || args[1] == "restore-intent") {
                            return DesktopAccount.Run(Assembly.GetExecutingAssembly().Location,
                                args[1] + " \"" + args[2] + "\" \"" + args[3] + "\"", Elevated());
                        }
                        if (args[1] != "capture" && args[1] != "restore") {
                            throw new ArgumentException("Unknown route operation.");
                        }
                        return DesktopAccount.Run(Assembly.GetExecutingAssembly().Location,
                            args[1] + " \"" + args[2] + "\"", Elevated());
                    case "user-setup":
                        if (args[2] != "install" && args[2] != "uninstall") throw new ArgumentException("Unknown setup operation.");
                        return DesktopAccount.Run(args[1], "setup " + args[2], Elevated());
                    case "capture": Routes.Capture(args[1]); return 0;
                    case "restore": Routes.Restore(args[1]); return 0;
                    case "save-intent": Routes.SaveIntent(args[1], args[2]); return 0;
                    case "restore-intent": Routes.RestoreIntent(args[1], args[2]); return 0;
                    case "default-dsp": Routes.DefaultDsp(args[1]); return 0;
                    default: throw new ArgumentException("Unknown driver setup operation.");
                }
            } catch (Exception error) {
                Console.Error.WriteLine(error.Message);
                if (!quiet && args.Length > 0 && args[0] == "apply") {
                    MessageBox.Show(error.Message, "Audivane driver setup", MessageBoxButtons.OK, MessageBoxIcon.Error);
                }
                return Failed;
            }
        }
    }
}
