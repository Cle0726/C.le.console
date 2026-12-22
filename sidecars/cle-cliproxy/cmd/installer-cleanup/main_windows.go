// Installer-only fallback for children orphaned by older C.le releases.
package main

import (
	"os"
	"path/filepath"
	"strings"
	"time"
	"unsafe"

	"golang.org/x/sys/windows"
)

var bundled = map[string]bool{
	"cle-cliproxy.exe": true, "cockpit-cliproxy.exe": true,
	"jimeng-api.exe": true, "cle-aws-quick.exe": true, "mihomo.exe": true,
}

// Use the same handle for validation and termination, even if the PID gets reused.
func stopChild(pid, session uint32, user *windows.SID, expected string) {
	h, err := windows.OpenProcess(windows.PROCESS_QUERY_LIMITED_INFORMATION|windows.PROCESS_TERMINATE|windows.SYNCHRONIZE, false, pid)
	if err != nil {
		return
	}
	defer windows.CloseHandle(h)
	var other uint32
	if windows.ProcessIdToSessionId(pid, &other) != nil || other != session {
		return
	}
	var token windows.Token
	if windows.OpenProcessToken(h, windows.TOKEN_QUERY, &token) != nil {
		return
	}
	defer token.Close()
	owner, err := token.GetTokenUser()
	if err != nil || !owner.User.Sid.Equals(user) {
		return
	}
	buf := make([]uint16, 32768)
	n := uint32(len(buf))
	if windows.QueryFullProcessImageName(h, 0, &buf[0], &n) != nil {
		return
	}
	image := windows.UTF16ToString(buf[:n])
	if !strings.EqualFold(filepath.Clean(image), expected) {
		return
	}
	src, err := os.Stat(image)
	if err != nil {
		return
	}
	dst, err := os.Stat(expected)
	if err != nil || !os.SameFile(src, dst) {
		return
	}
	if windows.TerminateProcess(h, 0) == nil {
		windows.WaitForSingleObject(h, 3000)
	}
}

func main() {
	if len(os.Args) != 2 || !filepath.IsAbs(os.Args[1]) {
		os.Exit(2)
	}
	root := filepath.Clean(os.Args[1])
	// Never act on a fresh install, portable folder or drive root.
	if filepath.Dir(root) == root {
		return
	}
	if _, err := os.Stat(filepath.Join(root, "C.le.控制台.exe")); err != nil {
		return
	}
	var session uint32
	if windows.ProcessIdToSessionId(uint32(os.Getpid()), &session) != nil {
		os.Exit(3)
	}
	user, err := windows.GetCurrentProcessToken().GetTokenUser()
	if err != nil {
		os.Exit(4)
	}
	// Allow children monitoring their parent to finish normally first.
	time.Sleep(1200 * time.Millisecond)
	snap, err := windows.CreateToolhelp32Snapshot(windows.TH32CS_SNAPPROCESS, 0)
	if err != nil {
		os.Exit(5)
	}
	defer windows.CloseHandle(snap)
	var entry windows.ProcessEntry32
	entry.Size = uint32(unsafe.Sizeof(entry))
	for err = windows.Process32First(snap, &entry); err == nil; err = windows.Process32Next(snap, &entry) {
		name := strings.ToLower(windows.UTF16ToString(entry.ExeFile[:]))
		if bundled[name] {
			stopChild(entry.ProcessID, session, user.User.Sid, filepath.Join(root, name))
		}
	}
}
