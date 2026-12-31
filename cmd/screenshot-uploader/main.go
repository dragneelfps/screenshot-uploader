package main

import (
	"flag"
	"fmt"
	"os"

	fyneapp "fyne.io/fyne/v2/app"

	"screenshot-uploader/internal/apppaths"
	"screenshot-uploader/internal/config"
	"screenshot-uploader/internal/credentials"
	"screenshot-uploader/internal/engine"
	"screenshot-uploader/internal/logging"
	"screenshot-uploader/internal/store"
	"screenshot-uploader/internal/ui"
)

func main() {
	background := flag.Bool("background", false, "start hidden in the system tray")
	flag.Parse()

	if err := run(*background); err != nil {
		fmt.Fprintln(os.Stderr, "screenshot-uploader:", err)
		os.Exit(1)
	}
}

func run(background bool) error {
	paths, err := apppaths.Default()
	if err != nil {
		return err
	}
	logger, closeLog, err := logging.New(paths.LogFile)
	if err != nil {
		return err
	}
	defer func() {
		if err := closeLog(); err != nil {
			fmt.Fprintln(os.Stderr, "close log:", err)
		}
	}()

	configs, err := config.NewStore(paths.ConfigFile)
	if err != nil {
		return err
	}
	uploads, err := store.Open(paths.Database)
	if err != nil {
		return err
	}
	defer uploads.Close()

	tokenStore, err := credentials.NewStore(paths.TokenDir)
	if err != nil {
		return err
	}

	eng := engine.New(configs, uploads, tokenStore, logger)
	if err := eng.Start(); err != nil {
		logger.Error("start engine", "error", err)
	}
	defer eng.Stop()

	fyneApp := fyneapp.NewWithID("io.github.screenshot-uploader")
	desktopUI := ui.New(fyneApp, configs, uploads, tokenStore, eng, logger, paths.LogFile)
	logger.Info("application started", "config", paths.ConfigFile, "database", paths.Database, "log", paths.LogFile)
	desktopUI.Run(background)
	logger.Info("application stopped")
	return nil
}
