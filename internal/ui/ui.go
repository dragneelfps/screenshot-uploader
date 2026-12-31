// Package ui provides the Fyne configuration window and desktop tray.
package ui

import (
	"context"
	"fmt"
	"log/slog"
	"net/url"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"fyne.io/fyne/v2"
	"fyne.io/fyne/v2/container"
	"fyne.io/fyne/v2/dialog"
	"fyne.io/fyne/v2/driver/desktop"
	"fyne.io/fyne/v2/layout"
	"fyne.io/fyne/v2/widget"

	"screenshot-uploader/internal/config"
	"screenshot-uploader/internal/credentials"
	"screenshot-uploader/internal/engine"
	"screenshot-uploader/internal/store"
)

type UI struct {
	app         fyne.App
	window      fyne.Window
	configs     *config.Store
	uploads     *store.Store
	credentials *credentials.Store
	engine      *engine.Engine
	logger      *slog.Logger
	logPath     string

	list    *fyne.Container
	rows    map[string]*configRow
	summary *widget.Label
	footer  *widget.Label

	reloadMu sync.Mutex
	quitOnce sync.Once
	done     chan struct{}
	tray     bool
}

type configRow struct {
	status *widget.Label
}

func New(
	app fyne.App,
	configs *config.Store,
	uploads *store.Store,
	credentials *credentials.Store,
	eng *engine.Engine,
	logger *slog.Logger,
	logPath string,
) *UI {
	u := &UI{
		app:         app,
		configs:     configs,
		uploads:     uploads,
		credentials: credentials,
		engine:      eng,
		logger:      logger,
		logPath:     logPath,
		rows:        make(map[string]*configRow),
		done:        make(chan struct{}),
	}

	u.window = app.NewWindow("Screenshot Uploader")
	u.window.Resize(fyne.NewSize(960, 640))
	app.SetIcon(appIcon)
	u.window.SetIcon(appIcon)

	title := widget.NewLabelWithStyle("Screenshot Uploader", fyne.TextAlignLeading, fyne.TextStyle{Bold: true})
	subtitle := widget.NewLabel("Automatically upload new images from folders you choose.")
	subtitle.TextStyle = fyne.TextStyle{Italic: true}
	subtitle.Wrapping = fyne.TextWrapWord
	heading := container.NewVBox(title, subtitle)

	addButton := widget.NewButton("Add folder", func() { u.showConfigDialog(nil) })
	quitButton := widget.NewButton("Quit", u.quit)
	headerActions := container.NewHBox(layout.NewSpacer(), addButton, quitButton)
	header := container.NewBorder(nil, nil, nil, headerActions, heading)

	u.summary = widget.NewLabel("Starting…")
	u.summary.TextStyle = fyne.TextStyle{Bold: true}
	u.summary.Wrapping = fyne.TextWrapWord

	u.list = container.NewVBox()
	scroll := container.NewVScroll(u.list)
	scroll.SetMinSize(fyne.NewSize(700, 400))

	u.footer = widget.NewLabel("Logs: " + logPath)
	u.footer.TextStyle = fyne.TextStyle{Monospace: true}
	u.footer.Wrapping = fyne.TextWrapWord
	openLogs := widget.NewButton("Open log", u.openLog)
	footer := container.NewBorder(nil, nil, nil, openLogs, u.footer)

	body := container.NewBorder(
		container.NewVBox(header, widget.NewSeparator(), u.summary),
		footer,
		nil, nil,
		scroll,
	)
	u.window.SetContent(container.NewPadded(body))
	u.rebuildList()
	return u
}

// Run shows the window (unless background startup is requested and a tray is
// available) and blocks until the application exits.
func (u *UI) Run(background bool) {
	u.tray = u.setupTray()
	if u.tray {
		u.window.SetCloseIntercept(func() {
			u.window.Hide()
		})
	}
	u.window.Show()
	u.window.CenterOnScreen()
	if background && u.tray {
		u.window.Hide()
	}
	u.startStatusUpdates()
	u.app.Run()
	u.stop()
}

func (u *UI) setupTray() bool {
	desk, ok := u.app.(desktop.App)
	if !ok {
		return false
	}
	openItem := fyne.NewMenuItem("Open Screenshot Uploader", func() {
		u.window.Show()
		u.window.RequestFocus()
	})
	quitItem := fyne.NewMenuItem("Quit", u.quit)
	quitItem.IsQuit = true
	desk.SetSystemTrayIcon(appIcon)
	desk.SetSystemTrayMenu(fyne.NewMenu("Screenshot Uploader", openItem, fyne.NewMenuItemSeparator(), quitItem))
	return true
}

func (u *UI) rebuildList() {
	configs := u.configs.Configs()
	u.rows = make(map[string]*configRow, len(configs))
	u.list.Objects = nil
	if len(configs) == 0 {
		empty := widget.NewLabel("No folders configured yet. Choose “Add folder” to choose a local folder and its Google Drive destination.")
		empty.Wrapping = fyne.TextWrapWord
		u.list.Add(container.NewPadded(empty))
	} else {
		for _, cfg := range configs {
			u.list.Add(u.makeRow(cfg))
		}
	}
	u.list.Refresh()
	u.updateStatuses()
}

func (u *UI) makeRow(cfg config.Config) fyne.CanvasObject {
	meta := widget.NewLabel(fmt.Sprintf("Local: %s\nGoogle Drive: %s", cfg.LocalRoot, cfg.RemoteRoot))
	meta.Wrapping = fyne.TextWrapWord
	status := widget.NewLabel("Checking status…")
	status.Wrapping = fyne.TextWrapWord

	enabled := widget.NewCheck("Enabled", nil)
	enabled.SetChecked(cfg.Enabled)
	enabled.OnChanged = func(value bool) {
		if err := u.configs.SetEnabled(cfg.ID, value); err != nil {
			dialog.ShowError(err, u.window)
			u.rebuildList()
			return
		}
		u.reloadEngine()
	}

	editButton := widget.NewButton("Edit", func() {
		current, ok := u.configs.Config(cfg.ID)
		if !ok {
			u.rebuildList()
			return
		}
		u.showConfigDialog(&current)
	})
	retryButton := widget.NewButton("Retry", func() {
		u.summary.SetText("Retrying queued uploads…")
		go func() {
			err := u.engine.RetryConfig(cfg.ID)
			fyne.Do(func() {
				if err != nil {
					dialog.ShowError(err, u.window)
				}
				u.rebuildList()
			})
		}()
	})
	connected := u.credentials.Exists(cfg.ID)
	connectText := "Connect"
	if connected {
		connectText = "Reconnect"
	}
	connectButton := widget.NewButton(connectText, func() { u.connect(cfg) })
	disconnectButton := widget.NewButton("Disconnect", func() {
		dialog.ShowConfirm(
			"Disconnect Google Drive?",
			"New files will remain queued until this folder is connected again. Files already in Drive are not changed.",
			func(ok bool) {
				if !ok {
					return
				}
				if err := u.credentials.Delete(cfg.ID); err != nil {
					dialog.ShowError(err, u.window)
					return
				}
				u.reloadEngine()
			},
			u.window,
		)
	})
	disconnectButton.Importance = widget.LowImportance
	removeButton := widget.NewButton("Remove", func() {
		dialog.ShowConfirm(
			"Remove this configuration?",
			"The watcher and its pending queue entries will be removed. Files already uploaded to Google Drive are not deleted.",
			func(ok bool) {
				if !ok {
					return
				}
				if err := u.configs.Delete(cfg.ID); err != nil {
					dialog.ShowError(err, u.window)
					return
				}
				if err := u.uploads.DeleteConfig(context.Background(), cfg.ID); err != nil {
					u.logger.Warn("delete configuration queue", "config", cfg.ID, "error", err)
				}
				u.reloadEngine()
			},
			u.window,
		)
	})
	removeButton.Importance = widget.DangerImportance

	var connectionButtons []fyne.CanvasObject
	connectionButtons = append(connectionButtons, connectButton)
	if connected {
		connectionButtons = append(connectionButtons, disconnectButton)
	}
	actionObjects := []fyne.CanvasObject{
		enabled,
		layout.NewSpacer(),
		editButton,
		retryButton,
	}
	actionObjects = append(actionObjects, connectionButtons...)
	actionObjects = append(actionObjects, removeButton)
	actions := container.NewHBox(actionObjects...)

	card := widget.NewCard(cfg.Name, "Google Drive", container.NewVBox(meta, status, actions))
	u.rows[cfg.ID] = &configRow{status: status}
	return card
}

func (u *UI) updateStatuses() {
	status := u.engine.Status()
	configs := u.configs.Configs()
	enabled, connected := 0, 0
	for _, cfg := range configs {
		st := status.Configs[cfg.ID]
		row, ok := u.rows[cfg.ID]
		if ok {
			row.status.SetText(statusText(cfg, st))
			row.status.Refresh()
		}
		if cfg.Enabled {
			enabled++
		}
		if st.AuthReady {
			connected++
		}
	}
	running := "Stopped"
	if status.Running {
		running = "Running"
	}
	u.summary.SetText(fmt.Sprintf("%s  •  %d enabled  •  %d connected  •  queue is saved automatically", running, enabled, connected))
}

func statusText(cfg config.Config, status engine.ConfigStatus) string {
	if !cfg.Enabled {
		return "Paused. Enable this folder to watch for new images."
	}
	parts := make([]string, 0, 5)
	switch {
	case !status.AuthReady:
		parts = append(parts, "Google Drive is not connected")
	case !status.WatcherActive:
		parts = append(parts, "Watcher is not active")
	default:
		parts = append(parts, "Watching for new images")
	}
	var queueParts []string
	if status.Queue.Queued > 0 {
		queueParts = append(queueParts, fmt.Sprintf("%d queued", status.Queue.Queued))
	}
	if status.Queue.Uploading > 0 {
		queueParts = append(queueParts, fmt.Sprintf("%d uploading", status.Queue.Uploading))
	}
	if status.Queue.RetryWait > 0 {
		queueParts = append(queueParts, fmt.Sprintf("%d waiting to retry", status.Queue.RetryWait))
	}
	if status.Queue.Failed > 0 {
		queueParts = append(queueParts, fmt.Sprintf("%d failed", status.Queue.Failed))
	}
	if status.Queue.Uploaded > 0 {
		queueParts = append(queueParts, fmt.Sprintf("%d uploaded", status.Queue.Uploaded))
	}
	if len(queueParts) > 0 {
		parts = append(parts, strings.Join(queueParts, ", "))
	}
	if !status.Queue.LastSuccess.IsZero() {
		parts = append(parts, "last upload "+status.Queue.LastSuccess.Local().Format("2 Jan 15:04"))
	}
	message := status.Queue.LastError
	if status.RuntimeError != "" {
		message = status.RuntimeError
	}
	if message != "" {
		parts = append(parts, "Last error: "+truncate(message, 220))
	}
	return strings.Join(parts, "  •  ")
}

func truncate(value string, max int) string {
	value = strings.Join(strings.Fields(value), " ")
	if len(value) <= max {
		return value
	}
	return value[:max-1] + "…"
}

func (u *UI) reloadEngine() {
	u.summary.SetText("Applying configuration changes…")
	go func() {
		u.reloadMu.Lock()
		err := u.engine.Reload()
		u.reloadMu.Unlock()
		fyne.Do(func() {
			if err != nil {
				dialog.ShowError(err, u.window)
			}
			u.rebuildList()
		})
	}()
}

func (u *UI) startStatusUpdates() {
	go func() {
		ticker := time.NewTicker(2 * time.Second)
		defer ticker.Stop()
		for {
			select {
			case <-u.done:
				return
			case <-ticker.C:
				fyne.Do(u.updateStatuses)
			}
		}
	}()
}

func (u *UI) openLog() {
	logURL := &url.URL{Scheme: "file", Path: filepath.ToSlash(u.logPath)}
	if err := u.app.OpenURL(logURL); err != nil {
		dialog.ShowError(err, u.window)
	}
}

func (u *UI) quit() {
	u.quitOnce.Do(func() {
		close(u.done)
		u.app.Quit()
	})
}

func (u *UI) stop() {
	u.quitOnce.Do(func() { close(u.done) })
}
