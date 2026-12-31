package oauthconfig

import (
	"errors"
	"testing"
)

func clearEnv(t *testing.T) {
	t.Helper()
	t.Setenv(EnvClientID, "")
	t.Setenv(EnvClientSecret, "")
}

func preserveDefaults(t *testing.T) {
	t.Helper()
	oldID, oldSecret := DefaultClientID, DefaultClientSecret
	t.Cleanup(func() {
		DefaultClientID = oldID
		DefaultClientSecret = oldSecret
	})
}

func TestResolvePrecedence(t *testing.T) {
	clearEnv(t)
	preserveDefaults(t)
	DefaultClientID = "build-id"
	DefaultClientSecret = "build-secret"

	client, err := Resolve("legacy-id", "legacy-secret")
	if err != nil {
		t.Fatal(err)
	}
	if client.Source != "build" || client.ClientID != "build-id" {
		t.Fatalf("unexpected build client: %#v", client)
	}

	t.Setenv(EnvClientID, "env-id")
	t.Setenv(EnvClientSecret, "env-secret")
	client, err = Resolve("legacy-id", "legacy-secret")
	if err != nil {
		t.Fatal(err)
	}
	if client.Source != "environment" || client.ClientID != "env-id" {
		t.Fatalf("unexpected environment client: %#v", client)
	}
}

func TestResolveLegacyAndMissing(t *testing.T) {
	clearEnv(t)
	preserveDefaults(t)
	DefaultClientID = ""
	DefaultClientSecret = ""

	client, err := Resolve("legacy-id", "legacy-secret")
	if err != nil {
		t.Fatal(err)
	}
	if client.Source != "legacy configuration" {
		t.Fatalf("unexpected source: %q", client.Source)
	}

	_, err = Resolve("", "")
	if !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("error = %v, want ErrNotConfigured", err)
	}
}

func TestResolveRejectsPartialConfiguration(t *testing.T) {
	clearEnv(t)
	preserveDefaults(t)
	DefaultClientID = ""
	DefaultClientSecret = ""

	t.Setenv(EnvClientID, "env-id")
	if _, err := Resolve("", ""); err == nil {
		t.Fatal("expected partial environment configuration to fail")
	}

	DefaultClientID = "build-id"
	if _, err := Resolve("", ""); err == nil {
		t.Fatal("expected partial build configuration to fail")
	}

	DefaultClientID = ""
	if _, err := Resolve("legacy-id", ""); err == nil {
		t.Fatal("expected partial legacy configuration to fail")
	}
}
