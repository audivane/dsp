// SPDX-License-Identifier: AGPL-3.0-only
// From packaging/windows/tests in a Developer Command Prompt:
// csc /out:%TEMP%\RestoreRoutes.exe RestoreRoutes.cs ..\driver-setup\Routes.cs
// %TEMP%\RestoreRoutes.exe
// Uses fake endpoints and empty app routes. No driver or audio device required.
using System;
using System.IO;
using System.Linq;
using System.Xml.Serialization;

namespace AudivaneSetup {
    public class Endpoint {
        public string Id, Filter;
    }

    static class Endpoints {
        static readonly Endpoint[] Outputs = {
            new Endpoint { Id = "dsp", Filter = @"new\AudivaneDsp" },
            new Endpoint { Id = "direct", Filter = @"new\AudivaneDirect" },
            new Endpoint { Id = "physical", Filter = "speakers" },
        };
        static string[] defaults;
        static int poll;
        static bool delayed;

        public static string InterfaceInstanceId(string path) { return path; }
        public static string DefaultRender(int role) { return defaults[role]; }
        public static void SetDefaultRender(string id, int role) {
            if (poll < 5) throw new Exception("Wrote a default before Windows settled");
            defaults[role] = id;
        }
        public static Endpoint[] Render() {
            return poll == 0 && delayed ? Outputs.Skip(2).ToArray() : Outputs;
        }
        public static Endpoint[] Render(int mask) {
            // Physical fallback, then attach, then a late Windows policy change.
            if (++poll == 4) defaults = new[] { "direct", "direct", "direct" };
            return poll < 3 ? Outputs.Skip(2).ToArray() : Outputs;
        }

        static void Check(string path, Endpoint[] before, string[] roles, params string[] expected) {
            poll = 0;
            delayed = before.Any(endpoint => endpoint.Id == "oldDsp");
            defaults = new[] { "physical", "physical", "physical" };
            var saved = new SavedRoutes { Endpoints = before, Defaults = roles };
            using (var writer = File.Create(path)) new XmlSerializer(typeof(SavedRoutes)).Serialize(writer, saved);
            Routes.Restore(path);
            Routes.DefaultDsp(path);
            if (!defaults.SequenceEqual(expected)) throw new Exception("Unexpected roles: " + String.Join(", ", defaults));
        }

        static void Main() {
            var path = Path.GetTempFileName();
            try {
                Check(path, Outputs.Take(2).ToArray(), new[] { "dsp", "dsp", "dsp" }, "dsp", "dsp", "dsp");
                Check(path, Outputs.Take(2).ToArray(), new[] { "physical", "physical", "physical" },
                    "physical", "physical", "physical");
                Check(path, new[] {
                    new Endpoint { Id = "oldDsp", Filter = @"old\AudivaneDsp" },
                    new Endpoint { Id = "oldDirect", Filter = @"old\AudivaneDirect" },
                }, new[] { "oldDirect", "physical", "oldDsp" }, "direct", "physical", "dsp");
                Check(path, new Endpoint[0], new[] { "physical", "physical", "physical" }, "dsp", "dsp", "dsp");
            } finally {
                File.Delete(path);
            }
        }
    }
}
