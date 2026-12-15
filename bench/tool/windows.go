//go:build windows

// The Windows suite: `benchtool windows` checks and times `forge run`/`forge build` as a native
// Windows runtime (AppContainer), with no WSL, VM or bash. Same JSON lines as bench/run.sh.
//
//	benchtool windows -forge forge.exe -dir F:\scratch -out results [-n 30] [-api examples\demo\api]
//	benchtool engine -name NAME -cli "docker -c CONTEXT" -dir ... -out ...   the same for a Docker-compatible engine (Linux images)
//
// Run it as a normal user: `runas /trustlevel:0x20000 "..."` drops admin rights.
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"
	"unsafe"
)

func init() {
	modes["windows"] = windowsMain
	modes["engine"] = engineMain
	modes["probe"] = probe
	modes["ctrl"] = ctrl
}

var (
	k32      = syscall.NewLazyDLL("kernel32.dll")
	genCtrl  = k32.NewProc("GenerateConsoleCtrlEvent")
	setCtrl  = k32.NewProc("SetConsoleCtrlHandler")
	openProc = k32.NewProc("OpenProcess")
	memInfo  = k32.NewProc("K32GetProcessMemoryInfo")
)

// suite writes results for one runtime.
type suite struct {
	rt, dir, out string
	n            int
	failed       int
}

func (s *suite) rec(bench, c string, m map[string]any) {
	m["bench"], m["case"], m["runtime"] = bench, c, s.rt
	b, err := json.Marshal(m)
	die2(err)
	f, err := os.OpenFile(filepath.Join(s.out, bench+".jsonl"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
	die2(err)
	defer f.Close()
	_, err = f.Write(append(b, '\n'))
	die2(err)
}

// check records one pass/fail case.
func (s *suite) check(c, got, want string) {
	got, want = strings.TrimSpace(got), strings.TrimSpace(want)
	ok := got == want
	s.rec("conform", c, map[string]any{"pass": ok, "got": got[:min(len(got), 400)]})
	if ok {
		fmt.Printf("  %s %s: pass\n", s.rt, c)
		return
	}
	s.failed++
	fmt.Printf("  %s %s: FAIL (got %q, want %q)\n", s.rt, c, got, want)
}

// time runs argv n times after 3 warmups and records the wall time (or the time to the first output byte).
func (s *suite) time(bench, c string, n int, first bool, argv ...string) {
	var us []float64
	for i := 0; i < n+min(3, n); i++ {
		cmd := exec.Command(argv[0], argv[1:]...)
		out, err := cmd.StdoutPipe()
		die2(err)
		t0 := time.Now()
		die2(cmd.Start())
		if first {
			out.Read(make([]byte, 1))
		}
		at := time.Since(t0)
		new(bytes.Buffer).ReadFrom(out)
		if err := cmd.Wait(); err != nil {
			fmt.Printf("  %s %s %s: FAILED: %v\n", s.rt, bench, c, err)
			return
		}
		if !first {
			at = time.Since(t0)
		}
		if i >= min(3, n) {
			us = append(us, float64(at.Microseconds()))
		}
	}
	m := stats(us)
	fmt.Printf("  %s %s %s: p50 %.1f ms, p95 %.1f ms\n", s.rt, bench, c, m["p50_us"].(float64)/1000, m["p95_us"].(float64)/1000)
	s.rec(bench, c, m)
}

// once times one command and records milliseconds.
func (s *suite) once(bench, c string, cmd *exec.Cmd) bool {
	t0 := time.Now()
	out, err := cmd.CombinedOutput()
	ms := time.Since(t0).Milliseconds()
	if err != nil {
		fmt.Printf("  %s %s %s: FAILED: %v\n%s\n", s.rt, bench, c, err, tail(string(out), 600))
		return false
	}
	fmt.Printf("  %s %s %s: %d ms\n", s.rt, bench, c, ms)
	s.rec(bench, c, map[string]any{"ms": ms})
	return true
}

func tail(s string, n int) string { return s[max(0, len(s)-n):] }

type result struct {
	out, err string
	code     int
}

func run(stdin string, argv ...string) result {
	cmd := exec.Command(argv[0], argv[1:]...)
	var o, e bytes.Buffer
	cmd.Stdin, cmd.Stdout, cmd.Stderr = strings.NewReader(stdin), &o, &e
	err := cmd.Run()
	code := cmd.ProcessState.ExitCode()
	if err != nil && code < 0 {
		return result{o.String(), err.Error(), -1}
	}
	return result{o.String(), e.String(), code}
}

func yes(b bool) string { return map[bool]string{true: "yes", false: "no"}[b] }

func alive(pid int) bool {
	h, _, _ := openProc.Call(0x1000|0x100000, 0, uintptr(pid)) // QUERY_LIMITED_INFORMATION | SYNCHRONIZE
	if h == 0 {
		return false
	}
	defer syscall.CloseHandle(syscall.Handle(h))
	r, _ := syscall.WaitForSingleObject(syscall.Handle(h), 0)
	return r == syscall.WAIT_TIMEOUT
}

func waitFor(d time.Duration, f func() bool) bool {
	for end := time.Now().Add(d); time.Now().Before(end); time.Sleep(50 * time.Millisecond) {
		if f() {
			return true
		}
	}
	return f()
}

func acl(p string) string {
	out, err := exec.Command("icacls", p).CombinedOutput()
	die2(err)
	return string(out)
}

func readPid(p string) int {
	b, _ := os.ReadFile(p)
	n, _ := strconv.Atoi(strings.TrimSpace(string(b)))
	return n
}

func windowsMain(args []string) {
	fs := flag.NewFlagSet("windows", flag.ExitOnError)
	forge := fs.String("forge", "forge.exe", "the forge.exe to test")
	dir := fs.String("dir", "", "scratch dir (created, then removed)")
	out := fs.String("out", "results", "where the .jsonl files go")
	n := fs.Int("n", 30, "runs for start latency")
	api := fs.String("api", "", "a copy of examples/demo/api, for the build bench")
	fs.Parse(args)
	if _, err := os.Stat(*dir); *dir == "" || err == nil {
		die(fmt.Errorf("-dir must name a dir that doesn't exist yet"))
	}
	s := &suite{rt: "forge-windows", dir: *dir, out: *out, n: *n}
	die2(os.MkdirAll(*out, 0o755))
	root, vol := filepath.Join(*dir, "root"), filepath.Join(*dir, "vol")
	die2(os.MkdirAll(root, 0o755))
	die2(os.MkdirAll(vol, 0o755))
	defer os.RemoveAll(*dir)
	self, err := os.Executable()
	die2(err)
	b, err := os.ReadFile(self)
	die2(err)
	p := filepath.Join(root, "probe.exe")
	die2(os.WriteFile(p, b, 0o755))
	die2(os.WriteFile(filepath.Join(vol, "in"), []byte("from-host"), 0o644))

	_, e := os.Open(`\\.\PHYSICALDRIVE0`)
	fmt.Printf("== forge on Windows, admin rights: %s\n", yes(e == nil))
	s.conformForge(*forge, root, vol, p)
	s.benchForge(*forge, root, p, *api)
	fmt.Printf("%d checks failed\n", s.failed)
}

func (s *suite) conformForge(forge, root, vol, p string) {
	f := func(flags ...string) []string {
		return append([]string{forge, "run"}, append(flags, root, "--", p, "probe")...)
	}
	r := func(flags []string, cmd ...string) result { return run("", append(f(flags...), cmd...)...) }
	baseRoot, baseVol := acl(root), acl(vol)
	clean := func() string { return yes(acl(root) == baseRoot && acl(vol) == baseVol) }

	s.check("exit-code", fmt.Sprint(r(nil, "exit", "7").code), "7")
	s.check("missing-command", yes(run("", forge, "run", root, "--", "no-such-program.exe").code != 0), "yes")
	s.check("access-removed-after-failed-start", clean(), "yes")
	s.check("env", r([]string{"-e", "A=b c"}, "env", "A").out, "b c")
	s.check("args-kept", r(nil, "args", "a b", `"q"`, "", `c:\d e\`, "%PATH%").out, `["a b","\"q\"","","c:\\d e\\","%PATH%"]`)
	s.check("stdin", run("hello", append(f(), "cat")...).out, "hello")
	two := r(nil, "both")
	s.check("stderr-separate", two.out+"|"+two.err, "out|err")
	s.check("large-output", fmt.Sprint(len(r(nil, "big").out)), "20000000")
	s.check("working-dir-is-root", r(nil, "cwd").out, root)
	s.check("cmd.exe-starts-in-root", run("", forge, "run", root, "--", "cmd", "/c", "cd").out, root)
	s.check("root-writable", r(nil, "write", filepath.Join(root, "w")).out, "ok")
	s.check("volume-read", r([]string{"-v", vol}, "read", filepath.Join(vol, "in")).out, "from-host")
	s.check("volume-write", r([]string{"-v", vol}, "write", filepath.Join(vol, "w")).out, "ok")
	s.check("access-removed-after-run", clean(), "yes")
	s.check("volume-not-shared-is-denied", r(nil, "read", filepath.Join(vol, "in")).out, "denied")
	ro := []string{"-v", vol + ":ro"}
	s.check("volume-ro-read", r(ro, "read", filepath.Join(vol, "in")).out, "from-host")
	s.check("volume-ro-blocks-write", r(ro, "write", filepath.Join(vol, "ro")).out, "denied")
	s.check("volume-ro-blocks-overwrite", r(ro, "write", filepath.Join(vol, "in")).out, "denied")
	s.check("user-profile-denied", r(nil, "list", os.Getenv("USERPROFILE")).out, "denied")

	l, err := net.Listen("tcp", "127.0.0.1:0")
	die2(err)
	s.check("network-out-blocked", r(nil, "dial", "1.1.1.1:443").out, "blocked")
	s.check("network-loopback-blocked", r(nil, "dial", l.Addr().String()).out, "blocked")
	l.Close()
	pub := r([]string{"-p", "127.0.0.1:38299:80"}, "exit", "0")
	s.check("publish-says-unsupported", yes(pub.code != 0 && strings.Contains(pub.err, "not supported")), "yes")
	for _, c := range [][]string{{"up"}, {"ps"}, {"down"}, {"dev"}, {"pull", "alpine"}, {"push", "x", "y/z"}, {"exec", "x", "--", "y"}, {"mcp"}} {
		x := run("", append([]string{forge}, c...)...)
		s.check("linux-only-"+c[0], yes(x.code == 1 && !strings.Contains(x.err, "panicked") && strings.TrimSpace(x.err) != ""), "yes")
	}

	// Kill forge: the container and the processes it started must go with it.
	pids := filepath.Join(root, "pids")
	cmd := exec.Command(forge, f("--name", "killed")[1:]...)
	cmd.Args = append(cmd.Args, "spawn", pids)
	die2(cmd.Start())
	up := waitFor(10*time.Second, func() bool { return readPid(pids) > 0 && readPid(pids+".child") > 0 })
	a, b := readPid(pids), readPid(pids+".child")
	both := up && alive(a) && alive(b)
	cmd.Process.Kill()
	cmd.Wait()
	s.check("killing-forge-kills-the-tree", yes(both && waitFor(5*time.Second, func() bool { return !alive(a) && !alive(b) })), "yes")
	r([]string{"--name", "killed"}, "exit", "0") // removes what the killed run left
	s.check("next-run-removes-killed-runs-access", clean(), "yes")

	// Ctrl-C and Ctrl-Break, sent in a console of their own.
	for _, ev := range []string{"c", "break"} {
		os.Remove(pids)
		os.Remove(pids + ".child")
		self, err := os.Executable()
		die2(err)
		c := exec.Command(self, append([]string{"ctrl", ev, pids}, append(f("--name", "ctrl", "-v", vol), "spawn", pids)...)...)
		c.SysProcAttr = &syscall.SysProcAttr{CreationFlags: 0x08000000} // CREATE_NO_WINDOW: a new, hidden console
		o, err := c.CombinedOutput()
		if err != nil {
			o = append(o, err.Error()...)
		}
		a, b := readPid(pids), readPid(pids+".child")
		s.check("ctrl-"+ev+"-stops-container", fmt.Sprint(strings.TrimSpace(string(o)), " ", yes(a > 0 && !alive(a) && !alive(b))), "forge-exited yes")
		s.check("ctrl-"+ev+"-removes-access", clean(), "yes")
		r([]string{"--name", "ctrl", "-v", vol}, "exit", "0")
	}

	// 20 at once, each with its own name; then two with the same name, where one ends first.
	var wg sync.WaitGroup
	var mu sync.Mutex
	ok := 0
	for i := range 20 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if r([]string{"--name", fmt.Sprint("many", i)}, "env", "OS").out != "" {
				mu.Lock()
				ok++
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	s.check("20-starts-at-once", fmt.Sprint(ok), "20")
	s.check("access-removed-after-20-at-once", clean(), "yes")
	late := make(chan string)
	go func() { late <- r([]string{"-v", vol}, "late-read", "2s", filepath.Join(vol, "in")).out }()
	time.Sleep(time.Second)
	r([]string{"-v", vol}, "exit", "0")
	s.check("same-name-run-keeps-access", <-late, "from-host")
}

func (s *suite) benchForge(forge, root, p, api string) {
	fmt.Println("== timings")
	base := &suite{rt: "windows-process", dir: s.dir, out: s.out}
	base.time("start", "true", s.n, false, p, "probe", "exit", "0")
	base.time("start", "first-output", s.n, true, p, "probe", "cwd")
	s.time("start", "true", s.n, false, forge, "run", root, "--", p, "probe", "exit", "0")
	s.time("start", "first-output", s.n, true, forge, "run", root, "--", p, "probe", "cwd")

	// The folder's permissions are set on every file below it, twice per run.
	many := filepath.Join(s.dir, "many")
	for i := range 10000 {
		d := filepath.Join(many, fmt.Sprint(i/100))
		if i%100 == 0 {
			die2(os.MkdirAll(d, 0o755))
		}
		die2(os.WriteFile(filepath.Join(d, fmt.Sprint(i)), nil, 0o644))
	}
	s.time("start", "root-of-10000-files", 5, false, forge, "run", many, "--", "cmd", "/c", "exit 0")

	ready := filepath.Join(root, "pids")
	os.Remove(ready)
	os.Remove(ready + ".child")
	cmd := exec.Command(forge, "run", root, "--", p, "probe", "spawn", ready)
	die2(cmd.Start())
	waitFor(10*time.Second, func() bool { return readPid(ready+".child") > 0 })
	ws, private := memory(cmd.Process.Pid)
	fmt.Printf("  %s mem per-container: working set %d kB, private %d kB\n", s.rt, ws/1024, private/1024)
	s.rec("mem", "per-container", map[string]any{"rss_kb": ws / 1024, "anon_kb": private / 1024, "procs": 1})
	cmd.Process.Kill()
	cmd.Wait()

	if api == "" {
		return
	}
	w := filepath.Join(s.dir, "api")
	die2(os.CopyFS(w, os.DirFS(api)))
	os.RemoveAll(filepath.Join(w, "rootfs"))
	toml := "[build.go]\ncmd = '(if not exist rootfs mkdir rootfs) && go build -o rootfs\\api.exe .'\ninputs = [\"go.mod\", \"*.go\"]\noutputs = [\"rootfs\"]\nenv = { CGO_ENABLED = \"0\" }\n"
	die2(os.WriteFile(filepath.Join(w, "forge.build.toml"), []byte(toml), 0o644))
	data, cache := filepath.Join(s.dir, "data"), filepath.Join(s.dir, "gocache")
	build := func() *exec.Cmd {
		c := exec.Command(forge, "build", w)
		c.Env = append(os.Environ(), "XDG_DATA_HOME="+data, "LOCALAPPDATA="+data, "GOCACHE="+cache)
		return c
	}
	for i := range 3 {
		os.RemoveAll(data)
		os.RemoveAll(cache)
		os.RemoveAll(filepath.Join(w, "rootfs"))
		if !s.once("build", "cold", build()) {
			return
		}
		s.once("build", "no-change", build())
		edit(filepath.Join(w, "main.go"), fmt.Sprint("w", i))
		s.once("build", "one-line-edit", build())
	}
	s.check("build-output-runs", yes(fileExists(filepath.Join(w, "rootfs", "api.exe"))), "yes")
}

func fileExists(p string) bool { _, err := os.Stat(p); return err == nil }

// edit rewrites main.go's `const version`.
func edit(p, v string) {
	b, err := os.ReadFile(p)
	die2(err)
	lines := strings.Split(string(b), "\n")
	for i, l := range lines {
		if strings.HasPrefix(l, "const version = ") {
			lines[i] = fmt.Sprintf("const version = %q", v)
		}
	}
	die2(os.WriteFile(p, []byte(strings.Join(lines, "\n")), 0o644))
}

// memory returns a process's working set and private bytes.
func memory(pid int) (uint64, uint64) {
	h, err := syscall.OpenProcess(0x1000|0x10, false, uint32(pid))
	if err != nil {
		return 0, 0
	}
	defer syscall.CloseHandle(h)
	var m struct { // PROCESS_MEMORY_COUNTERS_EX
		cb, faults uint32
		v          [9]uintptr
	}
	m.cb = uint32(unsafe.Sizeof(m))
	memInfo.Call(uintptr(h), uintptr(unsafe.Pointer(&m)), uintptr(m.cb))
	return uint64(m.v[1]), uint64(m.v[8])
}

// ctrl EVENT READYFILE CMD...: run CMD in this console, then send the event to the whole console.
func ctrl(args []string) {
	setCtrl.Call(0, 0)                                   // "ignore Ctrl-C" is inherited, and started over SSH we have it: an interactive shell doesn't
	signal.Notify(make(chan os.Signal, 8), os.Interrupt) // a handler, not "ignore": children would inherit that
	cmd := exec.Command(args[2], args[3:]...)
	die2(cmd.Start())
	done := make(chan struct{})
	go func() { cmd.Wait(); close(done) }()
	waitFor(10*time.Second, func() bool { return readPid(args[1]+".child") > 0 })
	genCtrl.Call(map[string]uintptr{"c": 0, "break": 1}[args[0]], 0)
	select {
	case <-done:
		fmt.Println("forge-exited")
	case <-time.After(10 * time.Second):
		fmt.Println("forge-still-running")
		cmd.Process.Kill()
	}
}

// probe runs inside the container.
func probe(args []string) {
	verdict := func(err error) {
		switch {
		case err == nil:
			fmt.Print("ok")
		case errors.Is(err, os.ErrPermission):
			fmt.Print("denied")
		default:
			fmt.Print(err)
		}
	}
	read := func(p string) {
		if b, err := os.ReadFile(p); err == nil {
			os.Stdout.Write(b)
		} else {
			verdict(err)
		}
	}
	switch args[0] {
	case "exit":
		n, _ := strconv.Atoi(args[1])
		os.Exit(n)
	case "env":
		fmt.Print(os.Getenv(args[1]))
	case "args":
		b, _ := json.Marshal(args[1:])
		os.Stdout.Write(b)
	case "cat":
		var b bytes.Buffer
		b.ReadFrom(os.Stdin)
		os.Stdout.Write(b.Bytes())
	case "both":
		fmt.Print("out")
		fmt.Fprint(os.Stderr, "err")
	case "big":
		os.Stdout.Write(bytes.Repeat([]byte("x"), 20000000))
	case "cwd":
		d, _ := os.Getwd()
		fmt.Print(d)
	case "read":
		read(args[1])
	case "late-read":
		d, _ := time.ParseDuration(args[1])
		time.Sleep(d)
		read(args[2])
	case "write":
		verdict(os.WriteFile(args[1], []byte("x"), 0o644))
	case "list":
		_, err := os.ReadDir(args[1])
		verdict(err)
	case "dial":
		c, err := net.DialTimeout("tcp", args[1], 3*time.Second)
		if err != nil {
			fmt.Print("blocked")
			return
		}
		c.Close()
		fmt.Print("connected")
	case "spawn": // write our pid, start a child that writes its own, and wait forever
		die2(os.WriteFile(args[1], []byte(strconv.Itoa(os.Getpid())), 0o644))
		if len(args) == 2 {
			self, _ := os.Executable()
			die2(exec.Command(self, "probe", "spawn", args[1]+".child", "leaf").Start())
		}
		time.Sleep(time.Hour)
	}
}

// engineMain: the Linux-image benches of run.sh that make sense from a Windows host.
func engineMain(args []string) {
	fs := flag.NewFlagSet("engine", flag.ExitOnError)
	name := fs.String("name", "", "runtime name in the results")
	cli := fs.String("cli", "docker", "the CLI and its global flags")
	dir := fs.String("dir", "", "scratch dir (created, then removed)")
	out := fs.String("out", "results", "where the .jsonl files go")
	n := fs.Int("n", 30, "runs for start latency")
	linuxTool := fs.String("linux-tool", "", "benchtool built for linux")
	api := fs.String("api", "", "a copy of examples/demo/api with Dockerfile.api as its Dockerfile")
	compose := fs.String("compose", "", "bench/docker/compose.yml")
	fs.Parse(args)
	if _, err := os.Stat(*dir); *dir == "" || err == nil {
		die(fmt.Errorf("-dir must name a dir that doesn't exist yet"))
	}
	s := &suite{rt: *name, dir: *dir, out: *out, n: *n}
	die2(os.MkdirAll(*out, 0o755))
	bin, vol := filepath.Join(*dir, "bin"), filepath.Join(*dir, "vol")
	die2(os.MkdirAll(bin, 0o755))
	die2(os.MkdirAll(vol, 0o755))
	defer os.RemoveAll(*dir)
	b, err := os.ReadFile(*linuxTool)
	die2(err)
	die2(os.WriteFile(filepath.Join(bin, "benchtool"), b, 0o755))
	die2(os.WriteFile(filepath.Join(vol, "in"), []byte("from-host"), 0o644))

	base := strings.Fields(*cli)
	d := func(a ...string) []string { return append(append([]string{}, base...), a...) }
	c := func(flags []string, cmd ...string) []string {
		return append(d(append([]string{"run", "--rm", "-i", "--label", "forge-bench=1"}, flags...)...), append([]string{"alpine"}, cmd...)...)
	}
	must := func(a ...string) string {
		r := run("", d(a...)...)
		if r.code != 0 {
			die(fmt.Errorf("%v: %s", a, r.err))
		}
		return strings.TrimSpace(r.out)
	}
	fmt.Printf("== %s, server %s\n", *name, must("version", "-f", "{{.Server.Version}}"))
	must("pull", "-q", "alpine")

	sh := func(script string) result { return run("", c(nil, "sh", "-c", script)...) }
	s.check("exit-code", fmt.Sprint(sh("exit 7").code), "7")
	s.check("missing-command", fmt.Sprint(run("", c(nil, "/no/such/cmd")...).code), "127")
	s.check("env", run("", c([]string{"-e", "A=b c"}, "sh", "-c", `echo "$A"`)...).out, "b c")
	s.check("args-kept", run("", c(nil, "printf", "%s|", "a b", `"q"`, "", "$x")...).out, `a b|"q"||$x|`)
	s.check("stdin", run("hello", c(nil, "cat")...).out, "hello")
	s.check("stderr-separate", sh("echo out; echo err >&2").out, "out")
	s.check("large-output", fmt.Sprint(len(run("", c(nil, "head", "-c", "20000000", "/dev/zero")...).out)), "20000000")
	sh("touch /marker")
	s.check("fresh-root-each-run", sh("[ -e /marker ] || echo clean").out, "clean")
	v := []string{"-v", vol + ":/v"}
	s.check("volume-read", run("", c(v, "cat", "/v/in")...).out, "from-host")
	run("", c(v, "sh", "-c", "echo x > /v/out")...)
	got, _ := os.ReadFile(filepath.Join(vol, "out"))
	s.check("volume-write", string(got), "x")
	run("", c([]string{"-v", vol + ":/v:ro"}, "sh", "-c", "echo x > /v/ro")...)
	s.check("volume-ro-blocks-write", yes(!fileExists(filepath.Join(vol, "ro"))), "yes")
	var wg sync.WaitGroup
	var mu sync.Mutex
	ok := 0
	for range 20 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if strings.TrimSpace(run("", c(nil, "echo", "ok")...).out) == "ok" {
				mu.Lock()
				ok++
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	s.check("20-starts-at-once", fmt.Sprint(ok), "20")

	fmt.Println("== timings")
	s.time("start", "true", *n, false, c(nil, "/bin/true")...)
	s.time("start", "first-output", *n, true, c(nil, "echo", "hi")...)

	must("run", "-d", "--name", "forge-bench-http", "--label", "forge-bench=1", "-v", bin+":/b:ro", "-p", "127.0.0.1:38219:8080", "alpine", "/b/benchtool", "serve")
	url := "http://127.0.0.1:38219/"
	s.check("published-port", yes(waitFor(20*time.Second, func() bool {
		r, err := http.Get(url)
		if err == nil {
			r.Body.Close()
		}
		return err == nil && r.StatusCode == 200
	})), "yes")
	self, _ := os.Executable()
	for _, h := range []struct {
		c    string
		args []string
	}{{"keepalive-c1", []string{"-c", "1"}}, {"keepalive-c8", []string{"-c", "8"}}, {"newconn-c8", []string{"-c", "8", "-new"}}} {
		run("", append([]string{self, "http", "-url", url, "-d", "2s"}, h.args...)...)
		var m map[string]any
		die2(json.Unmarshal([]byte(run("", append([]string{self, "http", "-url", url, "-d", "10s"}, h.args...)...).out), &m))
		fmt.Printf("  %s http %s: %.0f req/s, %v errors\n", *name, h.c, m["rps"], m["errors"])
		s.rec("http", h.c, m)
	}
	must("rm", "-f", "forge-bench-http")

	if *api != "" {
		w := filepath.Join(*dir, "api")
		die2(os.CopyFS(w, os.DirFS(*api)))
		must("pull", "-q", "golang:1.26-alpine")
		build := func(extra ...string) *exec.Cmd {
			a := d(append([]string{"build", "-q", "-t", "forge-bench-api", "--label", "forge-bench=1"}, append(extra, w)...)...)
			return exec.Command(a[0], a[1:]...)
		}
		for i := range 5 {
			s.once("build", "cold", build("--no-cache"))
			build().Run()
			s.once("build", "no-change", build())
			edit(filepath.Join(w, "main.go"), fmt.Sprint("e", i))
			s.once("build", "one-line-edit", build())
		}
		if *compose != "" {
			must("pull", "-q", "redis:alpine")
			dc := func(a ...string) *exec.Cmd {
				x := d(append([]string{"compose", "-p", "forge-bench", "-f", *compose}, a...)...)
				return exec.Command(x[0], x[1:]...)
			}
			for range 5 {
				s.once("updown", "up", dc("up", "-d", "--wait"))
				s.once("updown", "down", dc("down"))
			}
			dc("down", "-v").Run()
		}
		must("image", "rm", "-f", "forge-bench-api")
	}
	fmt.Printf("%d checks failed\n", s.failed)
}
