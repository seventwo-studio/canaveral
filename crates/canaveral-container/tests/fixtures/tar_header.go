// The native fixture compares the scanner with Go's archive reader and writer.
package main

import (
	"archive/tar"
	"fmt"
	"io"
	"os"
	"time"
)

func main() {
	var err error
	if len(os.Args) == 2 && os.Args[1] == "write-pax" {
		err = writePAX()
	} else {
		err = checkDirectory()
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func checkDirectory() error {
	header, err := tar.NewReader(os.Stdin).Next()
	if err != nil {
		return err
	}
	if header.Typeflag != tar.TypeDir {
		return fmt.Errorf("expected a directory, got tar type %q", header.Typeflag)
	}
	return nil
}

func writePAX() error {
	input, err := os.Stdin.Stat()
	if err != nil {
		return err
	}
	writer := tar.NewWriter(os.Stdout)
	err = writer.WriteHeader(&tar.Header{
		Name:     "hello",
		Typeflag: tar.TypeReg,
		Mode:     0755,
		Size:     input.Size(),
		ModTime:  time.Unix(1700000000, 125000000),
		Format:   tar.FormatPAX,
	})
	if err != nil {
		return err
	}
	if _, err := io.Copy(writer, os.Stdin); err != nil {
		return err
	}
	return writer.Close()
}
