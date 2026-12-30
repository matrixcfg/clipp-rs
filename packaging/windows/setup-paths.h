#pragma once

#include <windows.h>
#include <algorithm>
#include <cwctype>
#include <filesystem>
#include <string>

struct Failure { DWORD code; std::wstring message; };
[[noreturn]] inline void fail(const wchar_t* message, DWORD code = ERROR_INVALID_DATA) { throw Failure{code, message}; }

inline void relative_spelling(const std::filesystem::path& path) {
    const auto& s = path.native();
    if (s.find_first_of(L":/\"<>|?*") != std::wstring::npos || (!s.empty() && s.back() == L'\\'))
        fail(L"Choose a folder on a local fixed drive.");
    if (s.starts_with(L'\\') || s.find(L"\\\\") != std::wstring::npos) fail(L"The folder name is invalid.");
    for (const auto& part : path) {
        const auto& n = part.native();
        if (n.empty() || n.back() == L'.' || n.back() == L' ' ||
            std::any_of(n.begin(), n.end(), [](wchar_t c) { return c < L' '; })) fail(L"The folder name is invalid.");
    }
}

inline void package_spelling(const std::filesystem::path& path) {
    // Reserve room for a drive root without consulting any particular volume.
    if (path.empty() || path.has_root_path() || path.native().size() >= MAX_PATH - 3)
        fail(L"The package file list is invalid.");
    relative_spelling(path);
}

inline void spelling(const std::filesystem::path& path) {
    const auto& s = path.native();
    if (s.size() < 3 || s.size() >= MAX_PATH || !std::iswalpha(s[0]) || s.compare(1, 2, L":\\") != 0 ||
        GetDriveTypeW(path.root_path().c_str()) != DRIVE_FIXED)
        fail(L"Choose a folder on a local fixed drive.");
    // Keep repeated separators after the drive root visible to the spelling checks.
    relative_spelling(s.substr(3));
}
