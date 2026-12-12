#!/usr/bin/env python3
"""Control a QEMU VirtIO-fs VM backed by the host kernel CephFS mount."""
import json, os, re, select, socket, subprocess, sys, time, uuid

node=sys.argv[1]
letter=node[-1]
serial_path=f'/tmp/cephfs-vfs-{letter}-serial.sock'
daemon_path=f'/tmp/cephfs-vfs-{letter}-daemon.sock'
for path in (serial_path,daemon_path):
 try: os.unlink(path)
 except FileNotFoundError: pass
daemon=subprocess.Popen(['/usr/libexec/virtiofsd','--socket-path',daemon_path,
 '--shared-dir','/tmp/remu-cephfs-qemu-bench/mount/vm-shared',
 '--sandbox','none','--cache','never','--log-level','warn'],stderr=subprocess.PIPE)
proc=None
serial=None
def emit(value):print(json.dumps(value),flush=True)
def until(pattern,timeout):
 deadline=time.monotonic()+timeout;log=''
 while time.monotonic()<deadline:
  if proc.poll() is not None:raise RuntimeError(f'QEMU exited {proc.returncode}: {proc.stderr.read().decode(errors="replace")[-1000:]}')
  ready,_,_=select.select([serial],[],[],min(1,deadline-time.monotonic()))
  if ready:
   data=serial.recv(65536)
   if not data:raise RuntimeError('serial closed')
   log+=data.decode(errors='replace')
   match=re.search(pattern,log)
   if match:return log,match
 raise RuntimeError(f'timeout {pattern!r}: {log[-1200:]}')
last_log=''
def run(body,timeout=180):
 global last_log
 tag=uuid.uuid4().hex[:12]
 line=f'{body}; r=$?; printf "\\n__END_{tag}__:%s\\n" "$r"\n'
 start=time.monotonic();serial.sendall(line.encode())
 log,match=until(r'\n__END_'+tag+r'__:(\d+)',timeout)
 last_log=log
 if match.group(1)!='0':raise RuntimeError(f'{body}: {log[-1200:]}')
 return round(time.monotonic()-start,3)
try:
 for _ in range(200):
  if os.path.exists(daemon_path):break
  if daemon.poll() is not None:raise RuntimeError('virtiofsd: '+daemon.stderr.read().decode(errors='replace')[-1000:])
  time.sleep(.05)
 else:raise RuntimeError('virtiofsd socket timeout')
 command=['qemu-system-x86_64','-machine','pc-i440fx-8.2,accel=kvm','-cpu','host',
  '-smp','1','-m','1024','-display','none','-monitor','none','-nic','none','-no-reboot',
  '-object','memory-backend-memfd,id=mem,size=1G,share=on','-numa','node,memdev=mem',
  '-kernel','/tmp/remu-cephfs-qemu-bench/cephfs-vmlinuz-virt','-initrd','/tmp/remu-cephfs-qemu-bench/cephfs-initramfs-virt',
  '-append','quiet root=UUID=07647992-cbd0-4764-b30c-0582996fa05f rootfstype=ext4 console=ttyS0,115200n8',
  '-drive','if=none,id=boot,file=/tmp/remu-cephfs-qemu-bench/qemu.img,format=raw,cache=writeback,aio=threads',
  '-device','virtio-blk-pci,drive=boot','-chardev',f'socket,id=vfs,path={daemon_path}',
  '-device','vhost-user-fs-pci,chardev=vfs,tag=remu-share',
  '-serial',f'unix:{serial_path},server=on,wait=off']
 proc=subprocess.Popen(command,stderr=subprocess.PIPE)
 for _ in range(200):
  if os.path.exists(serial_path):break
  if proc.poll() is not None:raise RuntimeError('QEMU: '+proc.stderr.read().decode(errors='replace')[-1000:])
  time.sleep(.05)
 else:raise RuntimeError('serial socket timeout')
 serial=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
 serial.connect(serial_path);serial.setblocking(False)
 until(r'[#] ',120)
 run('modprobe virtiofs && mkdir -p /mnt/remu-share && mount -t virtiofs remu-share /mnt/remu-share',60)
 emit({'ready':node,'pid':proc.pid})
 for line in sys.stdin:
  request=json.loads(line)
  if request.get('stop'):break
  try:seconds=run(request['command'],request.get('timeout',180));emit({'seconds':seconds,'log':last_log[-2000:]})
  except Exception as error:emit({'error':str(error)})
finally:
 if serial:serial.close()
 if proc:
  proc.terminate()
  try:proc.wait(timeout=10)
  except subprocess.TimeoutExpired:proc.kill();proc.wait()
 daemon.terminate()
 try:daemon.wait(timeout=10)
 except subprocess.TimeoutExpired:daemon.kill();daemon.wait()
 for path in (serial_path,daemon_path):
  try:os.unlink(path)
  except FileNotFoundError:pass
