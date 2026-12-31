// Package provider defines the cloud storage boundary used by the upload
// scheduler.
package provider

import (
	"context"
	"errors"
	"fmt"
)

type UploadRequest struct {
	LocalPath    string
	RelativePath string
	RemoteRoot   string
	RemoteFileID string
}

type UploadResult struct {
	RemoteFileID string
}

type Provider interface {
	Upload(ctx context.Context, req UploadRequest) (UploadResult, error)
	Test(ctx context.Context) error
}

type ErrorKind int

const (
	KindTransient ErrorKind = iota
	KindPermanent
	KindAuthRequired
)

// Error classifies a provider failure for queue retry decisions and UI messages.
type Error struct {
	Kind ErrorKind
	Err  error
}

func (e *Error) Error() string { return e.Err.Error() }
func (e *Error) Unwrap() error { return e.Err }

func NewError(kind ErrorKind, format string, args ...any) error {
	return &Error{Kind: kind, Err: fmt.Errorf(format, args...)}
}

func WrapError(kind ErrorKind, err error) error {
	if err == nil {
		return nil
	}
	var classified *Error
	if errors.As(err, &classified) {
		return err
	}
	return &Error{Kind: kind, Err: err}
}

func KindOf(err error) ErrorKind {
	var classified *Error
	if errors.As(err, &classified) {
		return classified.Kind
	}
	return KindTransient
}

func IsAuthRequired(err error) bool {
	return KindOf(err) == KindAuthRequired
}

func IsPermanent(err error) bool {
	return KindOf(err) == KindPermanent
}
