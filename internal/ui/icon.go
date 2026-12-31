package ui

import "fyne.io/fyne/v2"

var appIcon = fyne.NewStaticResource("screenshot-uploader.svg", []byte(`<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128">
  <rect width="128" height="128" rx="28" fill="#1364c8"/>
  <path d="M64 27v47m0 0 18-18m-18 18L46 56" fill="none" stroke="#fff" stroke-width="9" stroke-linecap="round" stroke-linejoin="round"/>
  <path d="M32 81v14c0 6 4 10 10 10h44c6 0 10-4 10-10V81" fill="none" stroke="#fff" stroke-width="9" stroke-linecap="round"/>
</svg>`))

func AppIcon() fyne.Resource { return appIcon }
