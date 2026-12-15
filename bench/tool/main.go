// benchtool: the measuring side of bench/run.sh. One static binary (CGO_ENABLED=0), so the same
// code runs on the host and, mounted read-only, inside alpine containers on both runtimes.
//
//	benchtool time [-n 30] [-warmup 3] [-first] [-before sh] -- cmd...   wall time (or to first stdout byte)
//	benchtool serve [-addr :8080]                           HTTP server: "ok\n" on every path
//	benchtool http -url URL [-c 8] [-d 5s] [-new]           load: keep-alive, or a new connection per request
//	benchtool echo [-addr :9000]                            TCP echo server
//	benchtool rtt -addr HOST:PORT [-n 20000] [-warmup 2000] 1-byte TCP round trips on one connection
//
// Every measuring mode prints one JSON object on stdout; durations are in microseconds.
package main

import (
	"bufio"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"sort"
	"sync"
	"sync/atomic"
	"time"
)

// modes only some platforms have: see windows.go.
var modes = map[string]func(args []string){}

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: benchtool time|serve|http|echo|rtt ...")
		os.Exit(2)
	}
	fs := flag.NewFlagSet(os.Args[1], flag.ExitOnError)
	switch os.Args[1] {
	case "time":
		n := fs.Int("n", 30, "measured runs")
		warm := fs.Int("warmup", 3, "unmeasured runs first")
		first := fs.Bool("first", false, "stop the clock at the first stdout byte")
		before := fs.String("before", "", "sh command run (untimed) before every run, e.g. to empty a cache")
		fs.Parse(os.Args[2:])
		timeCmd(fs.Args(), *n, *warm, *first, *before)
	case "serve":
		addr := fs.String("addr", ":8080", "listen address")
		fs.Parse(os.Args[2:])
		http.HandleFunc("/", func(w http.ResponseWriter, _ *http.Request) { io.WriteString(w, "ok\n") })
		die(http.ListenAndServe(*addr, nil))
	case "http":
		url := fs.String("url", "", "target")
		c := fs.Int("c", 8, "concurrent clients")
		d := fs.Duration("d", 5*time.Second, "duration")
		fresh := fs.Bool("new", false, "a new TCP connection for every request")
		fs.Parse(os.Args[2:])
		load(*url, *c, *d, *fresh)
	case "echo":
		addr := fs.String("addr", ":9000", "listen address")
		fs.Parse(os.Args[2:])
		echo(*addr)
	case "rtt":
		addr := fs.String("addr", "", "echo server")
		n := fs.Int("n", 20000, "measured round trips")
		warm := fs.Int("warmup", 2000, "unmeasured round trips first")
		fs.Parse(os.Args[2:])
		rtt(*addr, *n, *warm)
	default:
		f, ok := modes[os.Args[1]]
		if !ok {
			die(fmt.Errorf("unknown mode %q", os.Args[1]))
		}
		f(os.Args[2:])
	}
}

func die(err error) {
	fmt.Fprintln(os.Stderr, "benchtool:", err)
	os.Exit(1)
}

// stats turns samples into the JSON fields every mode reports.
func stats(us []float64) map[string]any {
	if len(us) == 0 {
		return map[string]any{"n": 0}
	}
	raw := append([]float64(nil), us...) // samples in run order
	sort.Float64s(us)
	sum := 0.0
	for _, v := range us {
		sum += v
	}
	q := func(p float64) float64 { return us[min(len(us)-1, int(p*float64(len(us))))] }
	return map[string]any{"n": len(us), "min_us": us[0], "p50_us": q(0.50), "p95_us": q(0.95),
		"p99_us": q(0.99), "max_us": us[len(us)-1], "mean_us": sum / float64(len(us)), "samples": raw}
}

func emit(m map[string]any) { die2(json.NewEncoder(os.Stdout).Encode(m)) }
func die2(err error) {
	if err != nil {
		die(err)
	}
}

func timeCmd(argv []string, n, warm int, first bool, before string) {
	if len(argv) == 0 {
		die(fmt.Errorf("time: no command"))
	}
	var us []float64
	for i := 0; i < warm+n; i++ {
		if before != "" {
			b := exec.Command("sh", "-c", before)
			b.Stdout, b.Stderr = os.Stderr, os.Stderr
			die2(b.Run())
		}
		cmd := exec.Command(argv[0], argv[1:]...)
		cmd.Stderr = os.Stderr
		out, err := cmd.StdoutPipe()
		die2(err)
		t0 := time.Now()
		die2(cmd.Start())
		var at time.Duration
		if first {
			b := make([]byte, 1)
			if _, err := out.Read(b); err != nil {
				die(fmt.Errorf("no output from %v: %v", argv, err))
			}
			at = time.Since(t0)
		}
		io.Copy(io.Discard, out)
		if err := cmd.Wait(); err != nil {
			die(fmt.Errorf("%v: %v", argv, err))
		}
		if !first {
			at = time.Since(t0)
		}
		if i >= warm {
			us = append(us, float64(at.Microseconds()))
		}
	}
	emit(stats(us))
}

func load(url string, c int, d time.Duration, fresh bool) {
	tr := &http.Transport{DisableKeepAlives: fresh, MaxIdleConnsPerHost: c}
	client := &http.Client{Transport: tr, Timeout: 5 * time.Second}
	var errs atomic.Int64
	var mu sync.Mutex
	var all []float64
	deadline := time.Now().Add(d)
	var wg sync.WaitGroup
	for range c {
		wg.Add(1)
		go func() {
			defer wg.Done()
			var mine []float64
			for time.Now().Before(deadline) {
				t0 := time.Now()
				resp, err := client.Get(url)
				if err == nil {
					_, err = io.Copy(io.Discard, resp.Body)
					resp.Body.Close()
					if resp.StatusCode != 200 {
						err = fmt.Errorf("status %d", resp.StatusCode)
					}
				}
				if err != nil {
					errs.Add(1)
					continue
				}
				mine = append(mine, float64(time.Since(t0).Microseconds()))
			}
			mu.Lock()
			all = append(all, mine...)
			mu.Unlock()
		}()
	}
	wg.Wait()
	m := stats(all)
	m["rps"] = float64(len(all)) / d.Seconds()
	m["errors"] = errs.Load()
	m["concurrency"] = c
	m["new_conn"] = fresh
	emit(m)
}

func echo(addr string) {
	l, err := net.Listen("tcp", addr)
	die2(err)
	for {
		c, err := l.Accept()
		if err != nil {
			continue
		}
		go func() { io.Copy(c, c); c.Close() }()
	}
}

func rtt(addr string, n, warm int) {
	var c net.Conn
	var err error
	for range 100 { // the server may still be starting
		if c, err = net.Dial("tcp", addr); err == nil {
			break
		}
		time.Sleep(100 * time.Millisecond)
	}
	die2(err)
	c.(*net.TCPConn).SetNoDelay(true)
	r := bufio.NewReader(c)
	b := []byte{'x'}
	var us []float64
	for i := 0; i < warm+n; i++ {
		t0 := time.Now()
		if _, err := c.Write(b); err != nil {
			die(err)
		}
		if _, err := r.ReadByte(); err != nil {
			die(err)
		}
		if i >= warm {
			us = append(us, float64(time.Since(t0).Nanoseconds())/1000)
		}
	}
	emit(stats(us))
}
