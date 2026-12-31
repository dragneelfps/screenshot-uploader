// Package logging creates an application logger that writes both to stderr and
// to a size-limited file.
package logging

import (
	"fmt"
	"io"
	"log/slog"
	"os"

	"gopkg.in/natefinch/lumberjack.v2"
)

type CloseFunc func() error

func New(logPath string) (*slog.Logger, CloseFunc, error) {
	rotator := &lumberjack.Logger{
		Filename:   logPath,
		MaxSize:    5,
		MaxBackups: 3,
		MaxAge:     30,
		Compress:   true,
	}
	writer := io.MultiWriter(os.Stderr, rotator)
	handler := slog.NewTextHandler(writer, &slog.HandlerOptions{Level: slog.LevelInfo})
	logger := slog.New(handler)
	closeFn := func() error {
		err1 := rotator.Close()
		if err1 != nil {
			return fmt.Errorf("close log file: %w", err1)
		}
		return nil
	}
	return logger, closeFn, nil
}
