// Package drive implements the Google Drive provider using the restricted
// drive.file scope. It can only see folders and files created by this app.
package drive

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path"
	"strings"
	"sync"

	"golang.org/x/oauth2"
	"golang.org/x/oauth2/google"
	"google.golang.org/api/googleapi"
	"google.golang.org/api/option"

	googledrive "google.golang.org/api/drive/v3"

	"screenshot-uploader/internal/provider"
)

const (
	driveFolderMimeType = "application/vnd.google-apps.folder"
	uploadChunkSize     = 8 * 1024 * 1024
)

// Client is safe for concurrent uploads. Folder creation is serialized so two
// workers cannot create duplicate remote directory trees.
type Client struct {
	service *googledrive.Service

	mu          sync.Mutex
	folderCache map[string]string
}

func New(ctx context.Context, clientID, clientSecret string, tokenJSON []byte) (*Client, error) {
	oauthConfig := &oauth2.Config{
		ClientID:     clientID,
		ClientSecret: clientSecret,
		Endpoint:     google.Endpoint,
		Scopes:       []string{Scope},
	}
	token := &oauth2.Token{}
	if err := json.Unmarshal(tokenJSON, token); err != nil {
		return nil, fmt.Errorf("decode stored Google credentials: %w", err)
	}
	tokenSource := oauthConfig.TokenSource(ctx, token)
	httpClient := oauth2.NewClient(ctx, tokenSource)
	service, err := googledrive.NewService(ctx, option.WithHTTPClient(httpClient))
	if err != nil {
		return nil, fmt.Errorf("create Google Drive client: %w", err)
	}
	return &Client{
		service:     service,
		folderCache: make(map[string]string),
	}, nil
}

func (c *Client) Test(ctx context.Context) error {
	_, err := c.service.Files.List().
		PageSize(1).
		Fields("files(id)").
		Context(ctx).
		Do()
	return classifyError(err)
}

func (c *Client) Upload(ctx context.Context, req provider.UploadRequest) (provider.UploadResult, error) {
	local, err := os.Open(req.LocalPath)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return provider.UploadResult{}, provider.NewError(provider.KindPermanent, "source file no longer exists: %s", req.LocalPath)
		}
		return provider.UploadResult{}, provider.WrapError(provider.KindTransient, fmt.Errorf("open %s: %w", req.LocalPath, err))
	}
	defer local.Close()

	info, err := local.Stat()
	if err != nil {
		return provider.UploadResult{}, provider.WrapError(provider.KindTransient, fmt.Errorf("stat %s: %w", req.LocalPath, err))
	}
	if info.IsDir() {
		return provider.UploadResult{}, provider.NewError(provider.KindPermanent, "source path is a directory: %s", req.LocalPath)
	}

	folderID, err := c.destinationFolder(ctx, req.RemoteRoot, req.RelativePath)
	if err != nil {
		return provider.UploadResult{}, err
	}

	name := path.Base(strings.ReplaceAll(req.RelativePath, "\\", "/"))
	remoteID := req.RemoteFileID
	if remoteID == "" {
		remoteID, err = c.findFile(ctx, folderID, name)
		if err != nil {
			return provider.UploadResult{}, err
		}
	}

	if remoteID != "" {
		result, err := c.updateFile(ctx, remoteID, local, name, info.Size())
		if err == nil {
			return result, nil
		}
		if !isNotFound(err) {
			return provider.UploadResult{}, err
		}
		// The previously recorded file was deleted in Drive. Recreate it.
	}

	// Seek back to the start if the failed update consumed part of the stream.
	if _, err := local.Seek(0, io.SeekStart); err != nil {
		return provider.UploadResult{}, provider.WrapError(provider.KindTransient, fmt.Errorf("rewind %s: %w", req.LocalPath, err))
	}
	result, err := c.createFile(ctx, folderID, local, name, info.Size())
	if err != nil {
		return provider.UploadResult{}, err
	}
	return result, nil
}

func (c *Client) createFile(ctx context.Context, folderID string, reader io.Reader, name string, expectedSize int64) (provider.UploadResult, error) {
	file, err := c.service.Files.Create(&googledrive.File{
		Name:    name,
		Parents: []string{folderID},
	}).
		Media(reader, googleapi.ChunkSize(uploadChunkSize)).
		Fields("id,size,md5Checksum").
		SupportsAllDrives(true).
		Context(ctx).
		Do()
	if err != nil {
		return provider.UploadResult{}, classifyError(err)
	}
	if err := verifyUploadSize(file, expectedSize); err != nil {
		return provider.UploadResult{}, err
	}
	return provider.UploadResult{RemoteFileID: file.Id}, nil
}

func (c *Client) updateFile(ctx context.Context, remoteID string, reader io.Reader, name string, expectedSize int64) (provider.UploadResult, error) {
	file, err := c.service.Files.Update(remoteID, &googledrive.File{Name: name}).
		Media(reader, googleapi.ChunkSize(uploadChunkSize)).
		Fields("id,size,md5Checksum").
		SupportsAllDrives(true).
		Context(ctx).
		Do()
	if err != nil {
		return provider.UploadResult{}, classifyError(err)
	}
	if err := verifyUploadSize(file, expectedSize); err != nil {
		return provider.UploadResult{}, err
	}
	return provider.UploadResult{RemoteFileID: file.Id}, nil
}

func verifyUploadSize(file *googledrive.File, expected int64) error {
	if file.Size > 0 && file.Size != expected {
		return provider.NewError(
			provider.KindTransient,
			"Google Drive reported an incomplete upload: sent %d bytes, expected %d",
			file.Size, expected,
		)
	}
	return nil
}

func (c *Client) destinationFolder(ctx context.Context, remoteRoot, relativePath string) (string, error) {
	rootSegments, err := remoteSegments(remoteRoot)
	if err != nil {
		return "", provider.WrapError(provider.KindPermanent, err)
	}
	relativePath = strings.ReplaceAll(relativePath, "\\", "/")
	dir := path.Dir(relativePath)
	segments := append([]string(nil), rootSegments...)
	if dir != "." && dir != "" {
		for _, segment := range strings.Split(dir, "/") {
			if segment != "" && segment != "." {
				segments = append(segments, segment)
			}
		}
	}

	c.mu.Lock()
	defer c.mu.Unlock()
	parentID := "root"
	cacheKey := ""
	for _, segment := range segments {
		cacheKey += "/" + segment
		if id, ok := c.folderCache[cacheKey]; ok {
			parentID = id
			continue
		}
		id, err := c.ensureFolder(ctx, parentID, segment)
		if err != nil {
			return "", err
		}
		c.folderCache[cacheKey] = id
		parentID = id
	}
	return parentID, nil
}

// ensureFolder must be called while c.mu is held.
func (c *Client) ensureFolder(ctx context.Context, parentID, name string) (string, error) {
	query := fmt.Sprintf(
		"name = '%s' and '%s' in parents and mimeType = '%s' and trashed = false",
		escapeQuery(name), escapeQuery(parentID), driveFolderMimeType,
	)
	list, err := c.service.Files.List().
		Q(query).
		PageSize(1).
		Fields("files(id)").
		SupportsAllDrives(true).
		IncludeItemsFromAllDrives(true).
		Context(ctx).
		Do()
	if err != nil {
		return "", classifyError(err)
	}
	if len(list.Files) > 0 {
		return list.Files[0].Id, nil
	}
	folder, err := c.service.Files.Create(&googledrive.File{
		Name:     name,
		MimeType: driveFolderMimeType,
		Parents:  []string{parentID},
	}).Fields("id").SupportsAllDrives(true).Context(ctx).Do()
	if err != nil {
		return "", classifyError(err)
	}
	return folder.Id, nil
}

func (c *Client) findFile(ctx context.Context, parentID, name string) (string, error) {
	query := fmt.Sprintf(
		"name = '%s' and '%s' in parents and mimeType != '%s' and trashed = false",
		escapeQuery(name), escapeQuery(parentID), driveFolderMimeType,
	)
	list, err := c.service.Files.List().
		Q(query).
		PageSize(1).
		Fields("files(id)").
		SupportsAllDrives(true).
		IncludeItemsFromAllDrives(true).
		Context(ctx).
		Do()
	if err != nil {
		return "", classifyError(err)
	}
	if len(list.Files) == 0 {
		return "", nil
	}
	return list.Files[0].Id, nil
}

func remoteSegments(remoteRoot string) ([]string, error) {
	raw := strings.ReplaceAll(strings.TrimSpace(remoteRoot), "\\", "/")
	for _, part := range strings.Split(raw, "/") {
		if part == ".." {
			return nil, errors.New("Google Drive remote folder must not contain parent segments")
		}
	}
	clean := path.Clean("/" + raw)
	clean = strings.TrimPrefix(clean, "/")
	if clean == "" || clean == "." {
		return nil, errors.New("Google Drive remote folder is required")
	}
	parts := strings.Split(clean, "/")
	for _, part := range parts {
		if part == "" || part == "." || part == ".." {
			return nil, errors.New("Google Drive remote folder contains an invalid path segment")
		}
	}
	return parts, nil
}

func escapeQuery(value string) string {
	value = strings.ReplaceAll(value, `\`, `\\`)
	return strings.ReplaceAll(value, `'`, `\'`)
}

func isNotFound(err error) bool {
	var apiErr *googleapi.Error
	return errors.As(err, &apiErr) && apiErr.Code == http.StatusNotFound
}

func classifyError(err error) error {
	if err == nil {
		return nil
	}
	if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return provider.WrapError(provider.KindTransient, err)
	}
	var classified *provider.Error
	if errors.As(err, &classified) {
		return err
	}
	if strings.Contains(strings.ToLower(err.Error()), "invalid_grant") ||
		strings.Contains(strings.ToLower(err.Error()), "unauthorized_client") {
		return provider.WrapError(provider.KindAuthRequired, fmt.Errorf("Google authorization is no longer valid: %w", err))
	}
	var apiErr *googleapi.Error
	if errors.As(err, &apiErr) {
		message := strings.TrimSpace(apiErr.Message)
		if message == "" {
			message = http.StatusText(apiErr.Code)
		}
		switch {
		case apiErr.Code == http.StatusUnauthorized:
			return provider.NewError(provider.KindAuthRequired, "Google Drive authorization is required: %s", message)
		case apiErr.Code == http.StatusForbidden:
			if isRateLimit(apiErr) {
				return provider.NewError(provider.KindTransient, "Google Drive rate limit: %s", message)
			}
			if hasReason(apiErr, "storageQuotaExceeded") {
				return provider.NewError(provider.KindPermanent, "Google Drive storage is full: %s", message)
			}
			return provider.NewError(provider.KindAuthRequired, "Google Drive permission denied: %s", message)
		case apiErr.Code == http.StatusTooManyRequests:
			return provider.NewError(provider.KindTransient, "Google Drive rate limit: %s", message)
		case apiErr.Code >= 500:
			return provider.NewError(provider.KindTransient, "Google Drive is temporarily unavailable (%d): %s", apiErr.Code, message)
		case apiErr.Code == http.StatusBadRequest || apiErr.Code == http.StatusNotFound:
			return provider.NewError(provider.KindPermanent, "Google Drive rejected the upload (%d): %s", apiErr.Code, message)
		default:
			return provider.NewError(provider.KindTransient, "Google Drive request failed (%d): %s", apiErr.Code, message)
		}
	}
	// Network failures are generally worth retrying. Unknown programming errors
	// are also retried, but surface with their original message in the UI.
	return provider.WrapError(provider.KindTransient, err)
}

func isRateLimit(apiErr *googleapi.Error) bool {
	if hasReason(apiErr, "rateLimitExceeded", "userRateLimitExceeded", "dailyLimitExceeded") {
		return true
	}
	message := strings.ToLower(apiErr.Message)
	return strings.Contains(message, "rate limit")
}

func hasReason(apiErr *googleapi.Error, reasons ...string) bool {
	for _, item := range apiErr.Errors {
		for _, reason := range reasons {
			if item.Reason == reason {
				return true
			}
		}
	}
	return false
}
