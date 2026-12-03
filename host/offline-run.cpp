// Local Windows AppContainer runner for the investigated title. No capabilities.
#define _WIN32_WINNT 0x0A00
#include <windows.h>
#include <userenv.h>
#include <sddl.h>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <vector>
#pragma comment(lib, "userenv.lib")
#pragma comment(lib, "advapi32.lib")

static void require(bool ok, const wchar_t* operation) {
    if (!ok) {
        fwprintf(stderr, L"%ls failed (Windows %lu)\n", operation, GetLastError());
        ExitProcess(125);
    }
}

int wmain(int argc, wchar_t** argv) {
    const wchar_t* profile = L"VIctoryTour30Public";
    PSID sid = nullptr;
    HRESULT hr = CreateAppContainerProfile(profile, profile, L"VIctory Tour 3.0", nullptr, 0, &sid);
    if (hr == HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS))
        hr = DeriveAppContainerSidFromAppContainerName(profile, &sid);
    if (FAILED(hr)) { fwprintf(stderr, L"AppContainer profile: 0x%08lx\n", hr); return 125; }
    LPWSTR stringSid = nullptr;
    require(ConvertSidToStringSidW(sid, &stringSid), L"profile SID");
    wprintf(L"%ls\n", stringSid); fflush(stdout); LocalFree(stringSid);
    if (argc == 2 && wcscmp(argv[1], L"--sid")==0) return 0;
    if (argc != 6) return 125; // timeout, trusted executable, command line, working directory, run log
    SECURITY_CAPABILITIES cap{}; cap.AppContainerSid = sid;
    STARTUPINFOEXW si{}; si.StartupInfo.cb = sizeof(si);
    SIZE_T size = 0; InitializeProcThreadAttributeList(nullptr, 2, 0, &size);
    std::vector<BYTE> attrs(size);
    si.lpAttributeList = reinterpret_cast<LPPROC_THREAD_ATTRIBUTE_LIST>(attrs.data());
    require(InitializeProcThreadAttributeList(si.lpAttributeList, 2, 0, &size), L"attribute list");
    require(UpdateProcThreadAttribute(si.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                                      &cap, sizeof(cap), nullptr, nullptr), L"zero capabilities");
    SECURITY_ATTRIBUTES sa{sizeof(sa), nullptr, TRUE};
    HANDLE handles[] = {
        CreateFileW(L"NUL", GENERIC_READ, FILE_SHARE_READ|FILE_SHARE_WRITE, &sa, OPEN_EXISTING, 0, nullptr),
        CreateFileW(argv[5], GENERIC_WRITE, FILE_SHARE_READ, &sa, CREATE_NEW, 0, nullptr)
    };
    require(handles[0]!=INVALID_HANDLE_VALUE && handles[1]!=INVALID_HANDLE_VALUE, L"private run handles");
    require(UpdateProcThreadAttribute(si.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                      handles, sizeof(handles), nullptr, nullptr), L"handle allowlist");
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = handles[0]; si.StartupInfo.hStdOutput = si.StartupInfo.hStdError = handles[1];
    HANDLE job = CreateJobObjectW(nullptr, nullptr); require(job!=nullptr, L"job object");
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits{};
    limits.BasicLimitInformation.LimitFlags=JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    require(SetInformationJobObject(job,JobObjectExtendedLimitInformation,&limits,sizeof(limits)), L"bounded process tree");
    PROCESS_INFORMATION pi{}; std::wstring cmd(argv[3]);
    require(CreateProcessW(argv[2], cmd.data(), nullptr, nullptr, TRUE,
        EXTENDED_STARTUPINFO_PRESENT|CREATE_SUSPENDED|CREATE_NO_WINDOW, nullptr, argv[4], &si.StartupInfo, &pi), L"isolated process");
    if (!AssignProcessToJobObject(job, pi.hProcess)) {
        TerminateProcess(pi.hProcess, 125); require(false, L"assign job");
    }
    HANDLE token = nullptr; require(OpenProcessToken(pi.hProcess,TOKEN_QUERY,&token), L"inspect token");
    DWORD isApp = 0, bytes = 0;
    require(GetTokenInformation(token, TokenIsAppContainer, &isApp, sizeof(isApp), &bytes) && isApp, L"verify isolated token");
    GetTokenInformation(token, TokenAppContainerSid, nullptr, 0, &bytes);
    std::vector<BYTE> tokenSid(bytes);
    require(GetTokenInformation(token, TokenAppContainerSid, tokenSid.data(), bytes, &bytes) &&
        EqualSid(sid, reinterpret_cast<TOKEN_APPCONTAINER_INFORMATION*>(tokenSid.data())->TokenAppContainer),
        L"verify profile");
    GetTokenInformation(token, TokenCapabilities, nullptr, 0, &bytes);
    std::vector<BYTE> caps(bytes);
    require(GetTokenInformation(token, TokenCapabilities, caps.data(), bytes, &bytes) &&
        reinterpret_cast<TOKEN_GROUPS*>(caps.data())->GroupCount==0, L"verify zero capabilities");
    require(ResumeThread(pi.hThread)!=DWORD(-1), L"start restricted process");
    wprintf(L"PID %lu, AppContainer verified, zero capabilities\n", pi.dwProcessId); fflush(stdout);
    wchar_t* end = nullptr;
    unsigned long seconds = wcstoul(argv[1], &end, 10);
    require(end != argv[1] && *end == 0 && seconds <= (INFINITE - 1) / 1000, L"timeout");
    DWORD wait = WaitForSingleObject(pi.hProcess, seconds ? seconds * 1000 : INFINITE);
    DWORD code=124;
    if (wait == WAIT_OBJECT_0) GetExitCodeProcess(pi.hProcess, &code);
    CloseHandle(job); CloseHandle(token); CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
    CloseHandle(handles[0]); CloseHandle(handles[1]); DeleteProcThreadAttributeList(si.lpAttributeList); FreeSid(sid);
    return static_cast<int>(code);
}
