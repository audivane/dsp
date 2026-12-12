// SPDX-License-Identifier: AGPL-3.0-only
// This native entry point stages the managed helper before the CLR starts.
#define WIN32_LEAN_AND_MEAN
#define UNICODE
#define _UNICODE
#include <windows.h>
#include <sddl.h>
#include <shellapi.h>
#include <shlobj.h>
#include <iostream>
#include <string>
#include <vector>

namespace {
constexpr int kManagedImage = 101;

struct Handle {
    HANDLE value;
    ~Handle() {
        if (value && value != INVALID_HANDLE_VALUE) CloseHandle(value);
    }
};

int Fail(const wchar_t* operation) {
    std::wcerr << L"Audivane driver setup: " << operation << L" failed (" << GetLastError() << L").\n";
    return 1;
}

std::wstring Quote(const std::wstring& input) {
    std::wstring output = L"\"";
    size_t slashes = 0;
    for (wchar_t c : input) {
        if (c == L'\\') {
            ++slashes;
            continue;
        }
        output.append(c == L'"' ? slashes * 2 + 1 : slashes, L'\\');
        output.push_back(c);
        slashes = 0;
    }
    output.append(slashes * 2, L'\\');
    output.push_back(L'"');
    return output;
}

std::wstring AccountSid(HANDLE token) {
    DWORD size = 0;
    GetTokenInformation(token, TokenUser, nullptr, 0, &size);
    std::vector<BYTE> bytes(size);
    if (!GetTokenInformation(token, TokenUser, bytes.data(), size, &size)) return {};
    PWSTR sid = nullptr;
    if (!ConvertSidToStringSidW(reinterpret_cast<TOKEN_USER*>(bytes.data())->User.Sid, &sid)) return {};
    std::wstring value(sid);
    LocalFree(sid);
    return value;
}

int WaitForResult(HANDLE process) {
    if (WaitForSingleObject(process, INFINITE) != WAIT_OBJECT_0) return Fail(L"waiting for the helper");
    DWORD status;
    if (!GetExitCodeProcess(process, &status)) return Fail(L"reading the helper status");
    return static_cast<int>(status);
}

int Elevate(HANDLE token, int argc, wchar_t** argv) {
    if (argc < 4 || argc > 5) return 1;
    wchar_t image[32768];
    DWORD length = GetModuleFileNameW(nullptr, image, ARRAYSIZE(image));
    if (!length || length == ARRAYSIZE(image)) return Fail(L"finding the launcher");
    std::wstring owner = AccountSid(token);
    if (owner.empty()) return Fail(L"reading the installer account");

    // Keep the file name bound to the extracted launcher throughout consent.
    Handle pin{CreateFileW(image, GENERIC_READ, FILE_SHARE_READ, nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr)};
    if (pin.value == INVALID_HANDLE_VALUE) return Fail(L"opening the launcher");

    auto args = L"apply " + Quote(argv[2]) + L" " + Quote(owner) + L" " + Quote(argv[3]);
    if (argc == 5) args += L" " + Quote(argv[4]);
    wchar_t system[MAX_PATH];
    if (!GetSystemDirectoryW(system, ARRAYSIZE(system))) return Fail(L"finding the system directory");
    SHELLEXECUTEINFOW exec{};
    exec.cbSize = sizeof(exec);
    exec.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
    exec.lpVerb = L"runas";
    exec.lpFile = image;
    exec.lpParameters = args.c_str();
    exec.lpDirectory = system;
    exec.nShow = SW_HIDE;
    if (!ShellExecuteExW(&exec)) {
        if (GetLastError() == ERROR_CANCELLED) return ERROR_CANCELLED;
        return Fail(L"requesting administrator access");
    }
    Handle child{exec.hProcess};
    return WaitForResult(child.value);
}

std::wstring StageDirectory(bool elevated) {
    wchar_t parent[MAX_PATH];
    if (elevated) {
        if (FAILED(SHGetFolderPathW(nullptr, CSIDL_PROGRAM_FILES, nullptr, SHGFP_TYPE_CURRENT, parent))) return {};
    } else {
        DWORD length = GetTempPathW(ARRAYSIZE(parent), parent);
        if (!length || length >= ARRAYSIZE(parent)) return {};
    }
    GUID id;
    if (FAILED(CoCreateGuid(&id))) return {};
    wchar_t name[40];
    if (!StringFromGUID2(id, name, ARRAYSIZE(name))) return {};
    auto path = std::wstring(parent) + L"\\AudivaneSetup-" + name;
    SECURITY_ATTRIBUTES attributes{sizeof(attributes), nullptr, FALSE};
    if (elevated) {
        // The CLR and the unelevated setup child can read this directory.
        // Only administrators and SYSTEM can write any of its contents.
        constexpr auto acl = L"O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;AU)";
        if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl, SDDL_REVISION_1, &attributes.lpSecurityDescriptor, nullptr)) return {};
    }
    BOOL created = CreateDirectoryW(path.c_str(), elevated ? &attributes : nullptr);
    DWORD error = GetLastError();
    if (attributes.lpSecurityDescriptor) LocalFree(attributes.lpSecurityDescriptor);
    SetLastError(error);
    return created ? path : std::wstring();
}

std::wstring SystemEnvironment(const std::wstring& directory) {
    wchar_t system[MAX_PATH], windows[MAX_PATH], programData[MAX_PATH], computer[MAX_COMPUTERNAME_LENGTH + 1];
    DWORD computerLength = ARRAYSIZE(computer);
    if (!GetSystemDirectoryW(system, ARRAYSIZE(system)) || !GetWindowsDirectoryW(windows, ARRAYSIZE(windows))
            || FAILED(SHGetFolderPathW(nullptr, CSIDL_COMMON_APPDATA, nullptr, SHGFP_TYPE_CURRENT, programData))
            || !GetComputerNameW(computer, &computerLength)) return {};

    // Never give the elevated CLR a user-supplied runtime or profiler setting.
    const std::wstring systemPath(system), windowsPath(windows);
    std::wstring environment;
    for (const auto& entry : {
            std::wstring(L"COMPUTERNAME=") + computer,
            L"COMSPEC=" + systemPath + L"\\cmd.exe",
            L"PATH=" + systemPath + L";" + windowsPath,
            std::wstring(L"PATHEXT=.COM;.EXE;.BAT;.CMD"),
            std::wstring(L"PROGRAMDATA=") + programData,
            L"SYSTEMDRIVE=" + windowsPath.substr(0, 2),
            L"SYSTEMROOT=" + windowsPath,
            L"TEMP=" + directory,
            L"TMP=" + directory,
            L"WINDIR=" + windowsPath,
        }) {
        environment.append(entry);
        environment.push_back(L'\0');
    }
    environment.push_back(L'\0');
    return environment;
}

bool WriteManagedImage(const std::wstring& path) {
    HRSRC resource = FindResourceW(nullptr, MAKEINTRESOURCEW(kManagedImage), RT_RCDATA);
    if (!resource) return false;
    HGLOBAL data = LoadResource(nullptr, resource);
    if (!data) return false;
    const DWORD size = SizeofResource(nullptr, resource);
    const void* bytes = LockResource(data);
    Handle output{CreateFileW(path.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, nullptr)};
    if (output.value == INVALID_HANDLE_VALUE) return false;
    DWORD written = 0;
    return WriteFile(output.value, bytes, size, &written, nullptr) && written == size;
}
}

int wmain(int argc, wchar_t** argv) {
    if (argc < 2) return 1;
    SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    Handle token{nullptr};
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token.value)) return Fail(L"opening the process token");
    TOKEN_ELEVATION tokenElevation{};
    DWORD used;
    if (!GetTokenInformation(token.value, TokenElevation, &tokenElevation, sizeof(tokenElevation), &used)) {
        return Fail(L"checking administrator access");
    }
    bool elevated = tokenElevation.TokenIsElevated != 0;
    if (!elevated && std::wstring(argv[1]) == L"launch") return Elevate(token.value, argc, argv);

    auto directory = StageDirectory(elevated);
    if (directory.empty()) return Fail(L"creating the helper directory");
    auto image = directory + L"\\AudivaneDriverManaged.exe";
    int result = 1;
    if (!WriteManagedImage(image)) {
        result = Fail(L"extracting the helper");
    } else {
        auto command = Quote(image);
        for (int i = 1; i < argc; ++i) command += L" " + Quote(argv[i]);
        STARTUPINFOW start{};
        start.cb = sizeof(start);
        start.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
        start.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
        start.hStdError = GetStdHandle(STD_ERROR_HANDLE);
        if (start.hStdOutput && start.hStdOutput != INVALID_HANDLE_VALUE) start.dwFlags = STARTF_USESTDHANDLES;
        PROCESS_INFORMATION child{};
        auto environment = elevated ? SystemEnvironment(directory) : std::wstring();
        if (elevated && environment.empty()) {
            result = Fail(L"preparing the system environment");
        } else if (CreateProcessW(image.c_str(), command.data(), nullptr, nullptr, TRUE,
                CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT, elevated ? environment.data() : nullptr,
                directory.c_str(), &start, &child)) {
            Handle process{child.hProcess}, thread{child.hThread};
            result = WaitForResult(process.value);
        } else {
            result = Fail(L"starting the helper");
        }
    }
    DeleteFileW(image.c_str());
    RemoveDirectoryW(directory.c_str());
    return result;
}
