#!/usr/bin/env python3
"""Build an isolated CUDA PyTorch EXT4 fixture from the host Linux Python ABI."""
import argparse
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import sysconfig


def run(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def copy_library(path, root):
    destination = root / str(path).lstrip("/")
    if not destination.exists():
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(path, destination, follow_symlinks=True)


def install_dependencies(root, libraries, package_dirs):
    env = dict(os.environ, LD_LIBRARY_PATH=":".join(str(path) for path in package_dirs))
    for binary in libraries:
        result = subprocess.run(["ldd", str(binary)], env=env, text=True, capture_output=True)
        for line in result.stdout.splitlines():
            match = re.search(r"(?:=>\s+|^\s+)(/\S+)\s+\(", line)
            if not match:
                continue
            path = Path(match.group(1))
            # The guest gets its own REMu libcuda, and the wheel's other CUDA
            # libraries already live inside its Python package directory.
            if str(path).startswith(("/usr/lib/wsl/", str(root) + "/")):
                continue
            if str(path).startswith(("/lib/", "/lib64/", "/usr/lib/")):
                copy_library(path, root)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, required=True)
    parser.add_argument("--torch-version", default="2.14.0+cu132")
    parser.add_argument("--resume", action="store_true", help="resume after packages have been installed in the fixture directory")
    args = parser.parse_args()
    work = args.directory.resolve()
    work.mkdir(parents=True, exist_ok=args.resume)
    root = work / "root"
    version = f"{sys.version_info.major}.{sys.version_info.minor}"
    python = Path(f"/usr/bin/python{version}")
    stdlib = Path(sysconfig.get_path("stdlib"))
    assert python.is_file() and stdlib.is_dir(), "run with the distribution Python"
    site = next((Path(p) for p in sys.path if p.startswith("/usr/local/lib/") and p.endswith(("dist-packages", "site-packages"))),
                Path(f"/usr/local/lib/python{version}/dist-packages"))
    packages = root / str(site).lstrip("/")
    if args.resume:
        assert (packages / "torch/__init__.py").is_file(), "PyTorch fixture packages are missing"
    else:
        for directory in ("usr/bin", "usr/lib", "usr/lib64", "usr/lib/wsl", "dev", "proc", "sys", "tmp", "etc"):
            (root / directory).mkdir(parents=True, exist_ok=True)
        (root / "lib").symlink_to("usr/lib")
        (root / "lib64").symlink_to("usr/lib64")
        shutil.copy2(python, root / "usr/bin" / python.name)
        shutil.copytree(stdlib, root / str(stdlib).lstrip("/"), symlinks=True)
        packages.mkdir(parents=True, exist_ok=True)
        (root / "etc/passwd").write_text("root:x:0:0:root:/root:/bin/sh\n")
        (root / "etc/group").write_text("root:x:0:\n")
        (root / "etc/nsswitch.conf").write_text("passwd: files\ngroup: files\nhosts: files dns\n")
        (root / "tmp").chmod(0o1777)
        # --target confines package installation to the disposable guest tree.
        run(str(python), "-m", "pip", "install", "--no-cache-dir", "--target", str(packages),
            "--index-url", "https://download.pytorch.org/whl/cu132", "torch==" + args.torch_version)

    for name, major, minor in (("urandom", 1, 9), ("random", 1, 8), ("null", 1, 3)):
        path = root / "dev" / name
        if not path.exists():
            os.mknod(path, stat.S_IFCHR | 0o666, os.makedev(major, minor))

    shared_libs = [p for p in packages.rglob("*.so*") if p.is_file()]
    native_dirs = sorted({p.parent for p in shared_libs if "nvidia" in p.parts or "torch" in p.parts})
    install_dependencies(root, [python, *stdlib.rglob("*.so"), *shared_libs], native_dirs)
    run("chroot", str(root), str(python), "-c", "import torch; print(torch.__version__, torch.version.cuda)")

    sdk = work / "cuda-sdk"
    (sdk / "include").mkdir(parents=True, exist_ok=True)
    (sdk / "lib").mkdir(exist_ok=True)
    extras = work / "sdk-13.2-extras"
    cccl = work / "sdk-cccl"
    if not any((packages / "nvidia").rglob("fatbinary_section.h")) and not any(extras.rglob("fatbinary_section.h")):
        run(str(python), "-m", "pip", "install", "--no-cache-dir", "--no-deps", "--target", str(extras),
            "--index-url", "https://pypi.nvidia.com", "nvidia-cuda-nvcc==13.2.78", "nvidia-cuda-crt==13.2.78")
    if not any(p.name == "target" and p.parent.name == "nv" for p in cccl.rglob("target")):
        run(str(python), "-m", "pip", "install", "--no-cache-dir", "--no-deps", "--target", str(cccl),
            "--index-url", "https://pypi.nvidia.com", "nvidia-cuda-cccl==13.2.75")
    includes = set()
    for source in (packages / "nvidia", extras / "nvidia"):
        for name in ("cuda.h", "cublas_v2.h", "fatbinary_section.h", "cuda_runtime_api.h"):
            includes.update(p.parent for p in source.rglob(name))
    includes.update(p.parent.parent for p in cccl.rglob("target") if p.parent.name == "nv")
    linked = set()
    for directory in sorted(includes, key=lambda p: (p.is_relative_to(extras), str(p))):
        for entry in directory.iterdir():
            target = sdk / "include" / entry.name
            if entry.name in linked:
                continue
            linked.add(entry.name)
            if target.is_symlink() and target.resolve() != entry.resolve():
                target.unlink()
            if not target.exists():
                target.symlink_to(entry)
    for name in ("cuda.h", "cuda_runtime_api.h", "cublas_v2.h", "cublasLt.h", "fatbinary_section.h"):
        assert (sdk / "include" / name).is_file(), f"missing CUDA SDK header: {name}"
    for name in ("libcudart.so.13", "libcublas.so.13", "libcublasLt.so.13"):
        matches = list(packages.rglob(name))
        assert len(matches) == 1, f"missing/ambiguous host CUDA library: {name}"
        target = sdk / "lib" / name
        if not target.exists(): target.symlink_to(matches[0])

    busybox = work / "busybox"
    host_busybox = shutil.which("busybox")
    if busybox.is_file():
        pass
    elif host_busybox and "not a dynamic executable" in subprocess.run(["ldd", host_busybox], capture_output=True, text=True).stderr:
        shutil.copy2(host_busybox, busybox)
    else:
        subprocess.run(["apt-get", "download", "busybox-static"], cwd=work, check=True)
        package = next(work.glob("busybox-static*.deb"))
        run("dpkg-deb", "-x", str(package), str(work / "busybox-package"))
        shutil.copy2(next((work / "busybox-package").rglob("busybox")), busybox)

    image = work / "pytorch.raw"
    # Leave space for ext4 metadata and the guest's small ordinary writes.
    used = int(subprocess.check_output(["du", "-sb", str(root)], text=True).split()[0])
    gib = (used + (1 << 30) - 1) // (1 << 30) + 2
    assert not image.exists(), "a fixture image already exists"
    run("truncate", "-s", f"{gib}G", str(image))
    run("mkfs.ext4", "-q", "-F", "-d", str(root), str(image))
    print(f"PYTORCH_DISK={image}\nCUDA_SDK={sdk}\nBUSYBOX={busybox}\nPYTORCH_PYTHON={python}", flush=True)


if __name__ == "__main__":
    main()
