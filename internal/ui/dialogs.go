package ui

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
	"time"

	"fyne.io/fyne/v2"
	"fyne.io/fyne/v2/container"
	"fyne.io/fyne/v2/dialog"
	"fyne.io/fyne/v2/widget"

	"screenshot-uploader/internal/config"
	"screenshot-uploader/internal/oauthconfig"
	"screenshot-uploader/internal/provider/drive"
)

func (u *UI) showConfigDialog(existing *config.Config) {
	title := "Add folder"
	nameEntry := widget.NewEntry()
	nameEntry.SetPlaceHolder("Work screenshots")
	rootEntry := widget.NewEntry()
	rootEntry.SetPlaceHolder(`C:\Users\you\Pictures\Screenshots`)
	remoteEntry := widget.NewEntry()
	remoteEntry.SetText(config.DefaultRemoteRoot)
	extensionsEntry := widget.NewEntry()
	extensionsEntry.SetText(strings.Join(config.DefaultExtensions, ", "))
	excludeEntry := widget.NewMultiLineEntry()
	excludeEntry.SetMinRowsVisible(2)
	excludeEntry.SetPlaceHolder("Optional glob patterns, one per line. Example: temp/*")
	enabledCheck := widget.NewCheck("Watch and upload while this configuration is enabled", nil)
	enabledCheck.SetChecked(true)
	providerSelect := widget.NewSelect([]string{"Google Drive"}, nil)
	providerSelect.SetSelected("Google Drive")
	providerSelect.Disable()

	if existing != nil {
		title = "Edit folder"
		nameEntry.SetText(existing.Name)
		rootEntry.SetText(existing.LocalRoot)
		remoteEntry.SetText(existing.RemoteRoot)
		extensionsEntry.SetText(strings.Join(existing.IncludeExtensions, ", "))
		excludeEntry.SetText(strings.Join(existing.ExcludePatterns, "\n"))
		enabledCheck.SetChecked(existing.Enabled)
	}

	browseButton := widget.NewButton("Browse…", func() {
		folderDialog := dialog.NewFolderOpen(func(uri fyne.ListableURI, err error) {
			if err != nil {
				dialog.ShowError(err, u.window)
				return
			}
			if uri != nil {
				rootEntry.SetText(uri.Path())
			}
		}, u.window)
		folderDialog.Show()
	})
	rootRow := container.NewBorder(nil, nil, nil, browseButton, rootEntry)

	form := widget.NewForm(
		widget.NewFormItem("Name", nameEntry),
		widget.NewFormItem("Local folder", rootRow),
		widget.NewFormItem("Provider", providerSelect),
		widget.NewFormItem("Drive folder", remoteEntry),
		widget.NewFormItem("Image extensions", extensionsEntry),
		widget.NewFormItem("Exclusions", excludeEntry),
		widget.NewFormItem("", enabledCheck),
	)
	help := widget.NewLabel("The local folder is scanned recursively. The Drive folder is created under files owned by Screenshot Uploader and may contain subfolders.")
	help.Wrapping = fyne.TextWrapWord

	var configDialog dialog.Dialog
	saveButton := widget.NewButton("Save", func() {
		cfg := config.Config{
			Name:              strings.TrimSpace(nameEntry.Text),
			LocalRoot:         strings.TrimSpace(rootEntry.Text),
			Provider:          config.ProviderGoogleDrive,
			RemoteRoot:        strings.TrimSpace(remoteEntry.Text),
			Enabled:           enabledCheck.Checked,
			IncludeExtensions: splitValues(extensionsEntry.Text),
			ExcludePatterns:   splitValues(excludeEntry.Text),
		}
		var err error
		if existing == nil {
			_, err = u.configs.Add(cfg)
		} else {
			cfg.ID = existing.ID
			err = u.configs.Update(cfg)
		}
		if err != nil {
			dialog.ShowError(err, u.window)
			return
		}
		configDialog.Hide()
		u.reloadEngine()
	})
	saveButton.Importance = widget.HighImportance
	cancelButton := widget.NewButton("Cancel", func() { configDialog.Hide() })
	buttons := container.NewBorder(nil, nil, nil, container.NewHBox(cancelButton, saveButton))

	content := container.NewVBox(form, help, buttons)
	configDialog = dialog.NewCustomWithoutButtons(title, content, u.window)
	configDialog.Show()
}

func (u *UI) connect(cfg config.Config) {
	legacy := u.configs.GoogleOAuth()
	oauthClient, err := oauthconfig.Resolve(legacy.ClientID, legacy.ClientSecret)
	if err != nil {
		dialog.ShowInformation(
			"Google sign-in is unavailable",
			"This copy of Screenshot Uploader was built without a Google sign-in configuration. Install an official build or contact the application distributor.",
			u.window,
		)
		return
	}

	progress := widget.NewProgressBarInfinite()
	progress.Start()
	message := widget.NewLabel("A browser window will open. Complete Google sign-in there; this window closes automatically.")
	message.Wrapping = fyne.TextWrapWord
	progressDialog := dialog.NewCustomWithoutButtons(
		"Connecting Google Drive",
		container.NewVBox(message, progress),
		u.window,
	)
	progressDialog.Show()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	go func() {
		defer cancel()
		token, err := drive.Authorize(ctx, oauthClient.ClientID, oauthClient.ClientSecret)
		if err != nil {
			fyne.Do(func() {
				progressDialog.Hide()
				dialog.ShowError(fmt.Errorf("connect Google Drive: %w", err), u.window)
			})
			return
		}
		raw, err := json.Marshal(token)
		if err != nil {
			fyne.Do(func() {
				progressDialog.Hide()
				dialog.ShowError(err, u.window)
			})
			return
		}
		driveClient, err := drive.New(ctx, oauthClient.ClientID, oauthClient.ClientSecret, raw)
		if err == nil {
			err = driveClient.Test(ctx)
		}
		if err != nil {
			fyne.Do(func() {
				progressDialog.Hide()
				dialog.ShowError(fmt.Errorf("verify Google Drive access: %w", err), u.window)
			})
			return
		}
		usedFallback, saveErr := u.credentials.Save(cfg.ID, raw)
		if saveErr != nil {
			fyne.Do(func() {
				progressDialog.Hide()
				dialog.ShowError(saveErr, u.window)
			})
			return
		}
		_ = u.uploads.RetryConfig(context.Background(), cfg.ID)
		u.reloadMu.Lock()
		reloadErr := u.engine.Reload()
		u.reloadMu.Unlock()
		fyne.Do(func() {
			progressDialog.Hide()
			if reloadErr != nil {
				dialog.ShowError(reloadErr, u.window)
			} else if usedFallback {
				dialog.ShowInformation(
					"Google Drive connected",
					"The operating system keychain was unavailable, so the token was stored in a protected file inside the app configuration directory.",
					u.window,
				)
			}
			u.rebuildList()
		})
	}()
}

func splitValues(value string) []string {
	parts := strings.FieldsFunc(value, func(r rune) bool {
		return r == ',' || r == '\n' || r == '\r' || r == ';'
	})
	out := make([]string, 0, len(parts))
	for _, part := range parts {
		if trimmed := strings.TrimSpace(part); trimmed != "" {
			out = append(out, trimmed)
		}
	}
	return out
}
