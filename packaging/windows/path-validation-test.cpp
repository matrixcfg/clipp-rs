// From a Visual Studio Developer Command Prompt in a scratch directory:
// cl /std:c++20 /EHsc /W4 /WX path\to\path-validation-test.cpp && path-validation-test.exe
#include <windows.h>
#include <cstdio>
#include <cstdlib>
#include <cwchar>
#include <filesystem>

// Model a machine with only D: fixed, without touching any drives.
static unsigned queries;
static UINT drive_type(const wchar_t* root) {
    ++queries;
    if (wcscmp(root, L"D:\\") == 0) return DRIVE_FIXED;
    if (wcscmp(root, L"E:\\") == 0) return DRIVE_REMOVABLE;
    if (wcscmp(root, L"Z:\\") == 0) return DRIVE_REMOTE;
    return DRIVE_NO_ROOT_DIR;
}
#define GetDriveTypeW drive_type
#include "setup-paths.h"
#undef GetDriveTypeW

static void expect(void (*validate)(const std::filesystem::path&), const std::wstring& name, bool valid) {
    try {
        validate(name);
        if (valid) return;
    } catch (const Failure& e) {
        if (!valid && e.code == ERROR_INVALID_DATA) return;
    }
    fwprintf(stderr, L"Expected %ls path: '%ls'\n", valid ? L"valid" : L"invalid", name.c_str());
    std::exit(1);
}

int main() {
    for (auto name : {L".clipp-rs-install.ini", L"Uninstall.exe", L"media\\ffmpeg.exe", L"folder name\\a.dll"})
        expect(package_spelling, name, true);
    for (auto name : {L"", L"\\file", L"/file", L"D:file", L"D:\\file", L"\\\\host\\share\\file", L"\\\\?\\D:\\file"})
        expect(package_spelling, name, false);
    expect(package_spelling, std::wstring(MAX_PATH - 4, L'a'), true);
    expect(package_spelling, std::wstring(MAX_PATH - 3, L'a'), false);
    if (queries) {
        fputs("MSI inventory validation queried a drive.\n", stderr);
        return 1;
    }

    expect(spelling, L"D:\\Programs\\clipp-rs", true);
    for (auto name : {L"C:\\app", L"E:\\app", L"Z:\\app"}) expect(spelling, name, false);
    if (queries != 4) {
        fputs("Expected one drive check per absolute path.\n", stderr);
        return 1;
    }
    expect(spelling, L"D:\\" + std::wstring(MAX_PATH - 4, L'a'), true);
    expect(spelling, L"D:\\" + std::wstring(MAX_PATH - 3, L'a'), false);
    for (auto name : {L"", L"app", L"D:app", L"D:/app", L"D:\\\\app", L"\\\\host\\share\\app"})
        expect(spelling, name, false);
    for (auto name : {L".", L"..", L"..\\file", L"dir\\.\\file", L"dir\\..\\file", L"dir\\\\file",
                      L"dir/file", L"dir\\", L"dir.\\file", L"dir \\file", L"file.", L"file ", L"file:stream",
                      L"bad\tname", L"a\"b", L"a<b", L"a>b", L"a|b", L"a?b", L"a*b"}) {
        expect(package_spelling, name, false);
        expect(spelling, std::wstring(L"D:\\") + name, false);
    }
    puts("Passed MSI inventory spelling and fixed-drive path checks.");
}
