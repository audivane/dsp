// SPDX-License-Identifier: AGPL-3.0-only
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Text.RegularExpressions;
using Microsoft.Win32;
using System.Xml.Serialization;

namespace AudivaneSetup {
    public sealed class SavedRoutes {
        public Endpoint[] Endpoints;
        public string[] Defaults;
        // Route intent only: the defaults right after the driver was removed.
        // A role that differs at restore was changed by the user and is kept.
        public string[] Fallback;
        public List<AppRoute> Apps = new List<AppRoute>();
        public List<StoredRoute> Stored = new List<StoredRoute>();
    }

    public sealed class AppRoute {
        public string App;
        public int Role;
        public string Endpoint;
    }

    public sealed class StoredRoute {
        public string Key;
        public string Identity;
        public string Slot;
        public string Endpoint;
        public string Marker;
    }

    // The same Windows audio policy interface that the daemon uses. Its
    // persisted endpoint methods address an application by a live process ID.
    sealed class AppPolicy : IDisposable {
        internal const string Prefix = @"\\?\SWD#MMDEVAPI#";
        internal const string Render = "#{e6327cad-dcec-4949-ae8a-991e976a79d2}";
        readonly IntPtr factory;
        readonly GetEndpoint get;
        readonly SetEndpoint set;

        [UnmanagedFunctionPointer(CallingConvention.Winapi)]
        delegate int GetEndpoint(IntPtr self, uint pid, int flow, int role, out IntPtr value);
        [UnmanagedFunctionPointer(CallingConvention.Winapi)]
        delegate int SetEndpoint(IntPtr self, uint pid, int flow, int role, IntPtr value);

        [DllImport("combase.dll")] static extern int RoInitialize(uint type);
        [DllImport("combase.dll")] static extern void RoUninitialize();
        [DllImport("combase.dll")] static extern int RoGetActivationFactory(IntPtr name, ref Guid iid, out IntPtr result);
        [DllImport("combase.dll", CharSet = CharSet.Unicode)]
        static extern int WindowsCreateString(string text, int length, out IntPtr value);
        [DllImport("combase.dll")] static extern int WindowsDeleteString(IntPtr value);
        [DllImport("combase.dll")] static extern IntPtr WindowsGetStringRawBuffer(IntPtr value, out int length);

        public AppPolicy() {
            Marshal.ThrowExceptionForHR(RoInitialize(0));
            const string name = "Windows.Media.Internal.AudioPolicyConfig";
            try {
                IntPtr runtimeClass;
                Marshal.ThrowExceptionForHR(WindowsCreateString(name, name.Length, out runtimeClass));
                try {
                    var iid = new Guid("ab3d4648-e242-459f-b02f-541c70306324");
                    Marshal.ThrowExceptionForHR(RoGetActivationFactory(runtimeClass, ref iid, out factory));
                } finally {
                    WindowsDeleteString(runtimeClass);
                }
                IntPtr vtable = Marshal.ReadIntPtr(factory);
                // Six IInspectable entries, then nineteen audio policy methods.
                set = (SetEndpoint)Marshal.GetDelegateForFunctionPointer(
                    Marshal.ReadIntPtr(vtable, 25 * IntPtr.Size), typeof(SetEndpoint));
                get = (GetEndpoint)Marshal.GetDelegateForFunctionPointer(
                    Marshal.ReadIntPtr(vtable, 26 * IntPtr.Size), typeof(GetEndpoint));
            } catch {
                if (factory != IntPtr.Zero) Marshal.Release(factory);
                RoUninitialize();
                throw;
            }
        }

        public string Get(uint pid, int role) {
            IntPtr result;
            if (get(factory, pid, 0, role, out result) < 0 || result == IntPtr.Zero) return null;
            try {
                int length;
                var pointer = WindowsGetStringRawBuffer(result, out length);
                var value = Marshal.PtrToStringUni(pointer, length);
                return EndpointId(value);
            } finally {
                WindowsDeleteString(result);
            }
        }

        public static string EndpointId(string path) {
            if (path != null && path.StartsWith(Prefix, StringComparison.OrdinalIgnoreCase)
                    && path.EndsWith(Render, StringComparison.OrdinalIgnoreCase)) {
                return path.Substring(Prefix.Length, path.Length - Prefix.Length - Render.Length);
            }
            return null;
        }

        public static string DevicePath(string endpoint) {
            return Prefix + endpoint + Render;
        }

        public void Set(uint pid, int role, string endpoint) {
            var path = DevicePath(endpoint);
            IntPtr value;
            Marshal.ThrowExceptionForHR(WindowsCreateString(path, path.Length, out value));
            try {
                Marshal.ThrowExceptionForHR(set(factory, pid, 0, role, value));
            } finally {
                WindowsDeleteString(value);
            }
        }

        public void Dispose() {
            Marshal.Release(factory);
            RoUninitialize();
        }
    }

    static class Routes {
        static readonly int[] Roles = { 0, 1, 2 };
        static readonly StringComparer Same = StringComparer.OrdinalIgnoreCase;
        static readonly XmlSerializer Serializer = new XmlSerializer(typeof(SavedRoutes));
        const string RoutingKey = @"Software\Microsoft\Multimedia\Audio\DefaultEndpoint";
        static readonly Regex AppKey = new Regex(@"^[0-9a-fA-F]{8}_[0-9]+$");
        static readonly string[] RenderSlots = { "000_000", "001_000", "002_000" };

        [DllImport("kernel32.dll", SetLastError = true)]
        static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
        [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
        static extern int GetApplicationUserModelId(IntPtr process, ref uint length, StringBuilder value);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
        static extern bool QueryFullProcessImageName(IntPtr process, uint flags, StringBuilder path, ref uint length);

        static string AppId(uint pid) {
            const uint QueryLimitedInformation = 0x1000;
            IntPtr process = OpenProcess(QueryLimitedInformation, false, pid);
            if (process == IntPtr.Zero) return null;
            try {
                var buffer = new StringBuilder(32768);
                uint size = (uint)buffer.Capacity;
                if (GetApplicationUserModelId(process, ref size, buffer) == 0) return buffer.ToString();
                size = (uint)buffer.Capacity;
                return QueryFullProcessImageName(process, 0, buffer, ref size) ? buffer.ToString() : null;
            } finally {
                CloseHandle(process);
            }
        }

        static Dictionary<string, uint> Apps() {
            var apps = new Dictionary<string, uint>(Same);
            int session;
            using (var current = Process.GetCurrentProcess()) session = current.SessionId;
            foreach (var process in Process.GetProcesses()) {
                using (process) {
                    try {
                        if (process.SessionId != session) continue;
                        uint pid = (uint)process.Id;
                        var app = AppId(pid);
                        if (app != null && !apps.ContainsKey(app)) apps.Add(app, pid);
                    } catch (System.ComponentModel.Win32Exception) {
                        // The process may have exited since enumeration.
                    } catch (InvalidOperationException) {
                        // The process may have exited since enumeration.
                    }
                }
            }
            return apps;
        }

        static HashSet<string> ActiveRenderIds() {
            const int Active = 1;
            return new HashSet<string>(Endpoints.Render(Active).Select(endpoint => endpoint.Id), Same);
        }

        static Endpoint[] AudivaneEndpoints() {
            return Endpoints.Render().Where(endpoint =>
                (endpoint.Filter.EndsWith(@"\AudivaneDsp", StringComparison.OrdinalIgnoreCase)
                    || endpoint.Filter.EndsWith(@"\AudivaneDirect", StringComparison.OrdinalIgnoreCase))
                && Endpoints.InterfaceInstanceId(endpoint.Filter) != null).ToArray();
        }

        static void CaptureStored(SavedRoutes saved, HashSet<string> ids) {
            // Windows' persisted policy also includes apps without a live PID.
            // Snapshot only render slots that refer to a verified Audivane ID.
            using (var root = Registry.CurrentUser.OpenSubKey(RoutingKey)) {
                if (root == null) return;
                foreach (string name in root.GetSubKeyNames()) {
                    if (!AppKey.IsMatch(name)) continue;
                    using (var key = root.OpenSubKey(name)) {
                        if (key == null) continue;
                        var identity = key.GetValue("") as string;
                        if (String.IsNullOrEmpty(identity)) continue;
                        foreach (string slot in RenderSlots) {
                            var endpoint = AppPolicy.EndpointId(key.GetValue(slot) as string);
                            if (endpoint != null && ids.Contains(endpoint)) {
                                saved.Stored.Add(new StoredRoute {
                                    Key = name, Identity = identity, Slot = slot, Endpoint = endpoint,
                                    Marker = key.GetValue(slot + "_p") as string,
                                });
                            }
                        }
                    }
                }
            }
        }

        static void RestoreStored(SavedRoutes saved, Dictionary<string, string> replacements) {
            using (var root = Registry.CurrentUser.OpenSubKey(RoutingKey, true)) {
                if (root == null) return;
                foreach (var route in saved.Stored) {
                    string next;
                    if (!AppKey.IsMatch(route.Key) || !RenderSlots.Contains(route.Slot)
                        || !replacements.TryGetValue(route.Endpoint, out next)) continue;
                    using (var key = root.OpenSubKey(route.Key, true)) {
                        if (key == null || !Same.Equals(route.Identity, key.GetValue("") as string)) continue;
                        var previous = key.GetValue(route.Slot);
                        if (previous != null && !Same.Equals(AppPolicy.DevicePath(route.Endpoint), previous as string)) continue;

                        var marker = key.GetValue(route.Slot + "_p");
                        Guid parsed;
                        if (marker == null && Guid.TryParse(route.Marker, out parsed)) {
                            key.SetValue(route.Slot + "_p", route.Marker, RegistryValueKind.String);
                        }
                        key.SetValue(route.Slot, AppPolicy.DevicePath(next), RegistryValueKind.String);
                    }
                }
            }
        }

        public static void Capture(string path) {
            var saved = new SavedRoutes { Endpoints = AudivaneEndpoints() };
            saved.Defaults = Roles.Select(Endpoints.DefaultRender).ToArray();
            var ids = new HashSet<string>(saved.Endpoints.Select(endpoint => endpoint.Id), Same);
            if (ids.Count != 0) {
                CaptureStored(saved, ids);
                using (var policy = new AppPolicy()) {
                    foreach (var app in Apps()) {
                        foreach (int role in Roles) {
                            string endpoint = policy.Get(app.Value, role);
                            if (endpoint != null && ids.Contains(endpoint)) {
                                saved.Apps.Add(new AppRoute { App = app.Key, Role = role, Endpoint = endpoint });
                            }
                        }
                    }
                }
            }
            using (var writer = File.Create(path)) Serializer.Serialize(writer, saved);
        }

        public static void Restore(string path) {
            SavedRoutes saved;
            using (var reader = File.OpenRead(path)) saved = (SavedRoutes)Serializer.Deserialize(reader);
            if (saved.Endpoints.Length == 0) return;

            var current = WaitForArrival();
            var replacements = Replacements(saved, current);
            // Windows may also have taken a physical role when our endpoints
            // arrived. Leave any other physical choice alone.
            var ours = new HashSet<string>(current.Select(endpoint => endpoint.Id), Same);
            var active = ActiveRenderIds();
            var errors = new List<string>();
            foreach (int role in Roles) {
                string old = At(saved.Defaults, role);
                if (old == null) continue;
                string now = Endpoints.DefaultRender(role);
                string next;
                if (!replacements.TryGetValue(old, out next)) {
                    if (!ours.Contains(now) || !active.Contains(old)) continue;
                    next = old;
                }
                if (!Same.Equals(next, now)) SetDefault(next, role, errors);
                if (!Same.Equals(next, Endpoints.DefaultRender(role))) {
                    errors.Add("Windows did not restore audio output role " + role + ".");
                }
            }
            ApplyApps(saved, replacements, errors);
        }

        static Dictionary<string, string> Replacements(SavedRoutes saved, Endpoint[] current) {
            var replacements = new Dictionary<string, string>(Same);
            foreach (var old in saved.Endpoints ?? new Endpoint[0]) {
                string circuit = Circuit(old.Filter);
                var matches = current.Where(endpoint => circuit != null && Same.Equals(circuit, Circuit(endpoint.Filter))).ToArray();
                if (matches.Length == 1 && !replacements.ContainsKey(old.Id)) replacements.Add(old.Id, matches[0].Id);
            }
            return replacements;
        }

        // Kept when a limited install removes the driver. A later full install
        // gives the Audivane routes back where the user has not changed them.
        public static void SaveIntent(string capture, string intent) {
            SavedRoutes saved;
            using (var reader = File.OpenRead(capture)) saved = (SavedRoutes)Serializer.Deserialize(reader);
            if (saved.Endpoints.Length == 0) return;
            saved.Fallback = Roles.Select(Endpoints.DefaultRender).ToArray();
            Directory.CreateDirectory(Path.GetDirectoryName(intent));
            using (var writer = File.Create(intent)) Serializer.Serialize(writer, saved);
        }

        // Best effort and once: the file is deleted after an attempt with the
        // driver's endpoints present. Endpoint IDs and device instances change
        // across a removal, so endpoints are matched by circuit. `capture` holds
        // the defaults just before this install: Windows can make a newly added
        // endpoint the default, which is not a user choice and is undone.
        public static void RestoreIntent(string path, string capture) {
            if (!File.Exists(path)) return;
            SavedRoutes saved;
            using (var reader = File.OpenRead(path)) saved = (SavedRoutes)Serializer.Deserialize(reader);
            string[] before = null;
            if (File.Exists(capture)) {
                using (var reader = File.OpenRead(capture)) before = ((SavedRoutes)Serializer.Deserialize(reader)).Defaults;
            }
            var current = WaitForArrival();
            if (current.Length == 0) return;
            try {
                var replacements = Replacements(saved, current);
                var ours = new HashSet<string>(current.Select(endpoint => endpoint.Id), Same);
                var errors = new List<string>();
                for (int role = 0; role < saved.Defaults.Length; ++role) {
                    string now = Endpoints.DefaultRender(role);
                    string pre = At(before, role);
                    string fallback = At(saved.Fallback, role);
                    // A role the user changed while the driver was gone keeps that choice.
                    string target = pre != null && fallback != null && !Same.Equals(pre, fallback) ? pre : At(saved.Defaults, role);
                    string next;
                    if (target != null && replacements.TryGetValue(target, out next)) target = next;
                    // Change only what this install moved: the role as it was before, or
                    // a new Audivane endpoint Windows picked on its own.
                    bool untouched = now == null || Same.Equals(now, pre) || (pre == null ? Same.Equals(now, fallback) : ours.Contains(now));
                    if (target == null || Same.Equals(target, now) || !untouched) continue;
                    SetDefault(target, role, errors);
                }
                ApplyApps(saved, replacements, errors);
            } finally {
                File.Delete(path);
            }
        }

        // A first full install (no Audivane endpoints before it, no saved intent):
        // make "DSP (Audivane)" the default for every role. Windows on its own
        // picks whichever new endpoint becomes active first (often Direct). A
        // role is changed only when it still has its pre-install default or an
        // Audivane endpoint Windows picked; one the user set meanwhile is kept.
        public static void DefaultDsp(string capture) {
            if (!File.Exists(capture)) return;
            SavedRoutes before;
            using (var reader = File.OpenRead(capture)) before = (SavedRoutes)Serializer.Deserialize(reader);
            if (before.Endpoints != null && before.Endpoints.Length != 0) return;
            var current = WaitForArrival();
            var dsp = current.Where(endpoint => endpoint.Filter.EndsWith(@"\AudivaneDsp", StringComparison.OrdinalIgnoreCase)).ToArray();
            if (dsp.Length != 1) return;
            var ours = new HashSet<string>(current.Select(endpoint => endpoint.Id), Same);
            var errors = new List<string>();
            foreach (int role in Roles) {
                string now = Endpoints.DefaultRender(role);
                string pre = At(before.Defaults, role);
                if (Same.Equals(now, dsp[0].Id)) continue;
                if (now != null && !ours.Contains(now) && !Same.Equals(now, pre)) continue;
                SetDefault(dsp[0].Id, role, errors);
            }
            if (errors.Count != 0) throw new InvalidOperationException(String.Join(Environment.NewLine, errors));
            Console.WriteLine("Made DSP (Audivane) the Windows default sound output.");
        }

        // Windows can make an endpoint the default when it first becomes active,
        // which happens once the engine attaches. Wait until the Audivane
        // endpoints are active and the defaults have settled (bounded).
        static Endpoint[] WaitForArrival() {
            var timer = Stopwatch.StartNew();
            string last = null;
            long since = 0;
            while (timer.ElapsedMilliseconds < 15000) {
                // The engine starts asynchronously. Do not count time on the
                // fallback device before both circuits are active as settled.
                var current = AudivaneEndpoints();
                var active = ActiveRenderIds();
                if (current.Length == 2 && current.All(endpoint => active.Contains(endpoint.Id))
                        && !Same.Equals(Circuit(current[0].Filter), Circuit(current[1].Filter))) {
                    string now = String.Join("|", current.Select(endpoint => endpoint.Id).OrderBy(id => id)
                        .Concat(Roles.Select(Endpoints.DefaultRender)));
                    if (now != last) {
                        last = now;
                        since = timer.ElapsedMilliseconds;
                    } else if (timer.ElapsedMilliseconds - since >= 2000) {
                        return current;
                    }
                } else {
                    last = null;
                }
                Thread.Sleep(250);
            }
            return AudivaneEndpoints();
        }

        static string At(string[] values, int index) {
            return values != null && index < values.Length ? values[index] : null;
        }

        static void SetDefault(string id, int role, List<string> errors) {
            // An endpoint can exist before the engine's attach makes it
            // available as the default. Allow the normal worker to attach.
            for (int attempt = 0; ; ++attempt) {
                try {
                    Endpoints.SetDefaultRender(id, role);
                    return;
                } catch (COMException error) {
                    if (attempt == 11) {
                        errors.Add(error.Message);
                        return;
                    }
                    Thread.Sleep(250);
                }
            }
        }

        static string Circuit(string filter) {
            if (filter == null) return null;
            int slash = filter.LastIndexOf('\\');
            return slash < 0 ? null : filter.Substring(slash + 1);
        }

        static void ApplyApps(SavedRoutes saved, Dictionary<string, string> replacements, List<string> errors) {
            if (saved.Apps.Count != 0) {
                var apps = Apps();
                using (var policy = new AppPolicy()) {
                    foreach (var route in saved.Apps) {
                        string next;
                        uint pid;
                        if (!replacements.TryGetValue(route.Endpoint, out next)) continue;
                        if (!apps.TryGetValue(route.App, out pid)) continue;
                        try {
                            var currentRoute = policy.Get(pid, route.Role);
                            if (currentRoute == null || Same.Equals(currentRoute, route.Endpoint)) {
                                if (!Same.Equals(next, currentRoute)) policy.Set(pid, route.Role, next);
                            }
                        } catch (COMException error) {
                            errors.Add(error.Message);
                        }
                    }
                }
            }
            if (saved.Stored.Count != 0) RestoreStored(saved, replacements);
            if (errors.Count != 0) throw new InvalidOperationException(String.Join(Environment.NewLine, errors));
        }
    }
}
