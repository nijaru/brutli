// Optional peer for github.com/nijaru/brotli. Build against a pinned checkout.
package main

import (
	"fmt"
	"io"
	"os"
	"runtime"
	"strconv"
	"strings"
	"time"

	"github.com/nijaru/brotli"
)

func check(err error) {
	if err != nil {
		panic(err)
	}
}
func number(arg string) int { value, err := strconv.Atoi(arg); check(err); return value }
func main() {
	mode := os.Args[1]
	q, n, limit := number(os.Args[2]), number(os.Args[3]), number(os.Args[4])
	input, err := io.ReadAll(os.Stdin)
	check(err)
	times := make([]time.Duration, n)
	var out []byte
	for i := 0; i < n; i++ {
		if mode != "reset" {
			out = nil
		}
		start := time.Now()
		switch mode {
		case "decode":
			out, err = brotli.DecodeLimit(nil, input, limit)
			check(err)
		case "encode", "reset":
			if i == 0 && mode == "reset" {
				out = make([]byte, 0, len(input)*2+1024)
			}
			out = brotli.Encode(out, input, q)
		default:
			panic(mode)
		}
		times[i] = time.Since(start)
	}
	_, err = os.Stdout.Write(out)
	check(err)
	for _, t := range times {
		fmt.Fprintln(os.Stderr, t.Nanoseconds())
	}
	if runtime.GOOS == "linux" {
		status, err := os.ReadFile("/proc/self/status")
		check(err)
		for _, line := range strings.Split(string(status), "\n") {
			if strings.HasPrefix(line, "VmHWM:") {
				fmt.Fprintln(os.Stderr, line)
			}
		}
	}
}
