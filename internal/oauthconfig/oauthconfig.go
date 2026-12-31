// Package oauthconfig resolves the Google OAuth application credentials used
// by every user of this build. End users authenticate their own Google account;
// they never provide the application's client credentials.
package oauthconfig

import (
	"errors"
	"fmt"
	"os"
	"strings"
)

const (
	EnvClientID     = "SU_GOOGLE_CLIENT_ID"
	EnvClientSecret = "SU_GOOGLE_CLIENT_SECRET"
)

// These values are injected by the release build script using Go's -X linker
// flag. They are application credentials, not per-user credentials. Values
// embedded in a desktop binary are necessarily extractable and must not be
// treated as confidential server secrets.
var (
	DefaultClientID     string
	DefaultClientSecret string
)

type Client struct {
	ClientID     string
	ClientSecret string
	Source       string
}

var ErrNotConfigured = errors.New(
	"this build does not include a Google OAuth client; the application distributor must configure one at build time",
)

// Resolve chooses the OAuth client for this build. Runtime environment values
// are intended for development, build-time defaults are used by releases, and
// legacy per-installation values remain supported for existing configurations.
func Resolve(legacyClientID, legacyClientSecret string) (Client, error) {
	envID := strings.TrimSpace(os.Getenv(EnvClientID))
	envSecret := strings.TrimSpace(os.Getenv(EnvClientSecret))
	if envID != "" || envSecret != "" {
		if envID == "" || envSecret == "" {
			return Client{}, fmt.Errorf("both %s and %s must be set", EnvClientID, EnvClientSecret)
		}
		return Client{ClientID: envID, ClientSecret: envSecret, Source: "environment"}, nil
	}

	defaultID := strings.TrimSpace(DefaultClientID)
	defaultSecret := strings.TrimSpace(DefaultClientSecret)
	if defaultID != "" || defaultSecret != "" {
		if defaultID == "" || defaultSecret == "" {
			return Client{}, errors.New("the build has an incomplete Google OAuth client configuration")
		}
		return Client{ClientID: defaultID, ClientSecret: defaultSecret, Source: "build"}, nil
	}

	legacyID := strings.TrimSpace(legacyClientID)
	legacySecret := strings.TrimSpace(legacyClientSecret)
	if legacyID != "" || legacySecret != "" {
		if legacyID == "" || legacySecret == "" {
			return Client{}, errors.New("the stored Google OAuth client configuration is incomplete")
		}
		return Client{ClientID: legacyID, ClientSecret: legacySecret, Source: "legacy configuration"}, nil
	}

	return Client{}, ErrNotConfigured
}

func IsConfigured(legacyClientID, legacyClientSecret string) bool {
	_, err := Resolve(legacyClientID, legacyClientSecret)
	return err == nil
}
