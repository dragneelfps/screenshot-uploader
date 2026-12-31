package drive

import (
	"context"
	"crypto/rand"
	"crypto/subtle"
	"encoding/hex"
	"errors"
	"fmt"
	"html"
	"net"
	"net/http"
	"strings"
	"time"

	"github.com/pkg/browser"
	"golang.org/x/oauth2"
	"golang.org/x/oauth2/google"
	googledrive "google.golang.org/api/drive/v3"
)

const Scope = googledrive.DriveFileScope

// Authorize runs an installed-application OAuth flow using a loopback callback
// and PKCE. It blocks until consent completes, fails, or ctx expires.
func Authorize(ctx context.Context, clientID, clientSecret string) (*oauth2.Token, error) {
	clientID = strings.TrimSpace(clientID)
	clientSecret = strings.TrimSpace(clientSecret)
	if clientID == "" || clientSecret == "" {
		return nil, errors.New("Google OAuth client ID and client secret are required")
	}

	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		return nil, fmt.Errorf("start OAuth callback listener: %w", err)
	}
	defer listener.Close()

	redirectURL := "http://" + listener.Addr().String() + "/oauth2/callback"
	oauthConfig := &oauth2.Config{
		ClientID:     clientID,
		ClientSecret: clientSecret,
		Endpoint:     google.Endpoint,
		RedirectURL:  redirectURL,
		Scopes:       []string{Scope},
	}

	stateBytes := make([]byte, 24)
	if _, err := rand.Read(stateBytes); err != nil {
		return nil, fmt.Errorf("create OAuth state: %w", err)
	}
	state := hex.EncodeToString(stateBytes)
	verifier := oauth2.GenerateVerifier()

	authURL := oauthConfig.AuthCodeURL(
		state,
		oauth2.AccessTypeOffline,
		oauth2.ApprovalForce,
		oauth2.S256ChallengeOption(verifier),
	)

	type callbackResult struct {
		code string
		err  error
	}
	result := make(chan callbackResult, 1)
	mux := http.NewServeMux()
	mux.HandleFunc("/oauth2/callback", func(w http.ResponseWriter, r *http.Request) {
		query := r.URL.Query()
		if query.Get("error") != "" {
			message := query.Get("error_description")
			if message == "" {
				message = query.Get("error")
			}
			select {
			case result <- callbackResult{err: fmt.Errorf("Google authorization failed: %s", message)}:
			default:
			}
			writeCallbackPage(w, false, message)
			return
		}
		if subtle.ConstantTimeCompare([]byte(query.Get("state")), []byte(state)) != 1 {
			select {
			case result <- callbackResult{err: errors.New("Google authorization returned an invalid state")}:
			default:
			}
			writeCallbackPage(w, false, "The authorization response could not be verified.")
			return
		}
		code := query.Get("code")
		if code == "" {
			select {
			case result <- callbackResult{err: errors.New("Google authorization returned no code")}:
			default:
			}
			writeCallbackPage(w, false, "No authorization code was returned.")
			return
		}
		select {
		case result <- callbackResult{code: code}:
		default:
		}
		writeCallbackPage(w, true, "")
	})

	server := &http.Server{
		Handler:           mux,
		ReadHeaderTimeout: 5 * time.Second,
	}
	serveDone := make(chan struct{})
	go func() {
		_ = server.Serve(listener)
		close(serveDone)
	}()
	defer func() {
		shutdownCtx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		_ = server.Shutdown(shutdownCtx)
		<-serveDone
	}()

	if err := browser.OpenURL(authURL); err != nil {
		return nil, fmt.Errorf("open the system browser: %w", err)
	}

	select {
	case <-ctx.Done():
		return nil, ctx.Err()
	case callback := <-result:
		if callback.err != nil {
			return nil, callback.err
		}
		token, err := oauthConfig.Exchange(ctx, callback.code, oauth2.VerifierOption(verifier))
		if err != nil {
			return nil, fmt.Errorf("exchange Google authorization code: %w", err)
		}
		if token.RefreshToken == "" {
			return nil, errors.New("Google did not return a refresh token; remove the app's access at myaccount.google.com/permissions and try again")
		}
		return token, nil
	}
}

func writeCallbackPage(w http.ResponseWriter, success bool, message string) {
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	status := http.StatusOK
	title := "Screenshot Uploader connected"
	body := "You can close this tab and return to the application."
	if !success {
		status = http.StatusBadRequest
		title = "Screenshot Uploader could not connect"
		body = message + " You can close this tab and try again."
	}
	w.WriteHeader(status)
	_, _ = fmt.Fprintf(w, `<!doctype html>
<html><head><meta charset="utf-8"><title>%s</title>
<style>body{font-family:system-ui,sans-serif;max-width:36rem;margin:15vh auto;padding:0 1.5rem;color:#17202a}h1{font-size:1.4rem}p{line-height:1.5}</style>
</head><body><h1>%s</h1><p>%s</p></body></html>`, html.EscapeString(title), html.EscapeString(title), html.EscapeString(body))
}
