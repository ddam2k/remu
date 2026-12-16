package main

import (
	"context"
	"fmt"
	"os"

	image "github.com/opencontainers/image-spec/specs-go/v1"
	"github.com/opencontainers/umoci/oci/cas/dir"
	"github.com/opencontainers/umoci/oci/casext"
	"github.com/opencontainers/umoci/oci/layer"
)

func unpack(layoutPath, root string) error {
	ctx := context.Background()
	layout, err := dir.Open(layoutPath)
	if err != nil {
		return fmt.Errorf("open OCI layout: %w", err)
	}
	defer layout.Close()
	engine := casext.NewEngine(layout)
	refs, err := engine.ResolveReference(ctx, "image")
	if err != nil {
		return fmt.Errorf("resolve OCI image: %w", err)
	}
	if len(refs) != 1 || refs[0].Descriptor().MediaType != image.MediaTypeImageManifest {
		return fmt.Errorf("installer layout must contain one image manifest tagged image")
	}
	manifestBlob, err := engine.FromDescriptor(ctx, refs[0].Descriptor())
	if err != nil {
		return fmt.Errorf("load OCI image manifest: %w", err)
	}
	defer manifestBlob.Close()
	manifest, ok := manifestBlob.Data.(image.Manifest)
	if !ok {
		return fmt.Errorf("invalid OCI image manifest")
	}
	return layer.UnpackRootfs(ctx, engine, root, manifest, &layer.UnpackOptions{
		OnDiskFormat: layer.DirRootfs{},
	})
}

func main() {
	if len(os.Args) != 3 {
		fmt.Fprintln(os.Stderr, "usage: remu-oci-unpack OCI_LAYOUT ROOTFS")
		os.Exit(2)
	}
	if err := unpack(os.Args[1], os.Args[2]); err != nil {
		fmt.Fprintf(os.Stderr, "apply OCI image layers: %v\n", err)
		os.Exit(1)
	}
}
