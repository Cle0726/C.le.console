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
	"cle-cliproxy.exe":     true,
	"cockpit-cliproxy.exe": true,
	"jimeng-api.exe":       true,
	"cle-aws-quick.exe":    true,
	"mihomo.exe":           true,
}

// Use one handle for validation and termination so PID reuse cannot hit another process.
// Match target binaries via os.SameFile (NTFS volume + file index) so Chinese usernames,
// 8.3 short paths, junctions, and casing differences never cause false negatives.
func stopChild(pid, session uint32, user *windows.SID, expected string) bool {
	dst, err := os.Stat(expected)
	if err != nil {
		return false
	}
	h, err := windows.OpenProcess(
		windows.PROCESS_QUERY_LIMITED_INFORMATION|windows.PROCESS_TERMINATE|windows.SYNCHRONIZE,
		false,
		pid,
	)
	if err != nil {
		return false
	}
	defer windows.CloseHandle(h)
	var other uint32
	if windows.ProcessIdToSessionId(pid, &other) != nil || other != session {
		return false
	}
	var token windows.Token
	if windows.OpenProcessToken(h, windows.TOKEN_QUERY, &token) != nil {
		return false
	}
	defer token.Close()
	owner, err := token.GetTokenUser()
	if err != nil || !owner.User.Sid.Equals(user) {
		return false
	}
	buf := make([]uint16, 32768)
	n := uint32(len(buf))
	if windows.QueryFullProcessImageName(h, 0, &buf[0], &n) != nil {
		return false
	}
	image := windows.UTF16ToString(buf[:n])
	src, err := os.Stat(image)
	if err != nil || !os.SameFile(src, dst) {
		return false
	}
	if windows.TerminateProcess(h, 0) == nil {
		_, _ = windows.WaitForSingleObject(h, 5000)
		return true
	}
	return false
}

func sweepBundled(root string, session uint32, user *windows.SID) int {
	snap, err := windows.CreateToolhelp32Snapshot(windows.TH32CS_SNAPPROCESS, 0)
	if err != nil {
		os.Exit(5)
	}
	defer windows.CloseHandle(snap)
	var entry windows.ProcessEntry32
	entry.Size = uint32(unsafe.Sizeof(entry))
	stopped := 0
	for err = windows.Process32First(snap, &entry); err == nil; err = windows.Process32Next(snap, &entry) {
		name := strings.ToLower(windows.UTF16ToString(entry.ExeFile[:]))
		if bundled[name] {
			if stopChild(entry.ProcessID, session, user, filepath.Join(root, name)) {
				stopped++
			}
		}
	}
	return stopped
}

func hasExistingInstallMarker(root string) bool {
	for _, marker := range []string{"C.le.控制台.exe", "uninstall.exe"} {
		if _, err := os.Stat(filepath.Join(root, marker)); err == nil {
			return true
		}
	}
	return false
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
	if !hasExistingInstallMarker(root) {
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
	sweepBundled(root, session, user.User.Sid)
	// Second pass catches any sidecar briefly respawned while the parent exited.
	time.Sleep(300 * time.Millisecond)
	sweepBundled(root, session, user.User.Sid)
}
