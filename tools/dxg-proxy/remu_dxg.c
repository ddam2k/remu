// SPDX-License-Identifier: GPL-2.0
/*
 * Experimental REMu Linux frontend for the WSL D3DKMT ioctl ABI.
 * The wire argument contains buffer offsets instead of userspace pointers.
 */
#include <linux/completion.h>
#include <linux/fs.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/mman.h>
#include <linux/sched/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/scatterlist.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <linux/virtio.h>
#include <linux/virtio_config.h>
#include <linux/virtio_ids.h>

#define REMU_DXG_ID 0xff00
#define REMU_DXG_VERSION 1
#define REMU_CUDA_VERSION 4
#define REMU_CUDA_IOCTL _IOWR('R', 0x40, struct dxg_packet)
#define REMU_CUDA_STAGING_IOCTL _IOW('R', 0x41, struct cuda_staging_user)
#define CUDA_STAGING_SETUP 22
#define CUDA_STAGING_SIZE ((32UL << 20) + (64UL << 10))
#define CUDA_WIRE_PAGE 4096UL
#define MAX_MESSAGE (256 * 1024)
#define MAX_REFS 196
#define FENCE_BASE (128ULL << 30)
#define FENCE_LIMIT 256

struct dxg_packet {
	u32 command;
	u32 size;
	s32 result;
	u32 version;
	u8 body[];
};

struct cuda_staging_user {
	u64 address;
	u64 size;
};

struct dxg_client {
	struct virtqueue *queue;
	struct mutex lock;
	struct completion completion;
	struct miscdevice misc;
	bool connected;
	bool cuda_ready;
	struct dxg_pin *cuda_pin;
	struct dxg_packet *cuda_reset_request, *cuda_reset_response;
	pid_t owner;
	unsigned int opens;
	struct list_head pins;
	struct list_head fences;
	struct list_head contexts;
};

static struct dxg_client client;

struct dxg_pin {
	struct list_head list;
	struct page **pages;
	unsigned int count;
	u32 device, resource, handle;
};

struct dxg_fence {
	struct list_head list;
	unsigned long address;
	u32 device, context, handle;
};

struct dxg_context {
	struct list_head list;
	u32 handle, device;
};

struct wire_ref {
	size_t field, offset, length;
	u64 user;
	bool output;
	struct dxg_pin *pin;
	size_t item;
};

struct transaction {
	struct dxg_packet *request, *response;
	size_t end;
	struct wire_ref *refs;
	unsigned int count;
};

static u32 get32(const u8 *data, size_t offset)
{
	u32 value;

	memcpy(&value, data + offset, sizeof(value));
	return value;
}

static u64 get64(const u8 *data, size_t offset)
{
	u64 value;

	memcpy(&value, data + offset, sizeof(value));
	return value;
}

static void put64(u8 *data, size_t offset, u64 value)
{
	memcpy(data + offset, &value, sizeof(value));
}

static void dxg_complete(struct virtqueue *queue)
{
	complete(&client.completion);
}

static unsigned long map_fence(u64 gpa)
{
	struct vm_area_struct *vma;
	unsigned long va;
	int ret = -EINVAL;

	if (gpa < FENCE_BASE || gpa >= FENCE_BASE + FENCE_LIMIT * PAGE_SIZE ||
	    gpa & ~PAGE_MASK)
		return -EINVAL;
	va = vm_mmap(NULL, 0, PAGE_SIZE, PROT_READ | PROT_WRITE,
		     MAP_SHARED | MAP_ANONYMOUS, 0);
	if (IS_ERR_VALUE(va))
		return va;
	mmap_write_lock(current->mm);
	vma = find_vma(current->mm, va);
	if (vma && vma->vm_start == va) {
		vma->vm_pgoff = gpa >> PAGE_SHIFT;
		ret = io_remap_pfn_range(vma, va, gpa >> PAGE_SHIFT, PAGE_SIZE,
					 vma->vm_page_prot);
	}
	mmap_write_unlock(current->mm);
	if (ret) {
		vm_munmap(va, PAGE_SIZE);
		return ret;
	}
	return va;
}

static int track_fence(u8 *body, unsigned int command, size_t field)
{
	struct dxg_fence *fence = kzalloc(sizeof(*fence), GFP_KERNEL);
	struct dxg_context *context;
	unsigned long address;

	if (!fence)
		return -ENOMEM;
	address = map_fence(get64(body, field));
	if (IS_ERR_VALUE(address)) {
		kfree(fence);
		return address;
	}
	fence->address = address;
	if (command == 0xc0204707) {
		fence->handle = get32(body, 8);
		fence->device = get32(body, 0);
	} else if (command == 0xc0604710) {
		fence->handle = get32(body, 88);
		fence->device = get32(body, 0);
	} else {
		fence->handle = get32(body, 24);
		fence->context = get32(body, 0);
		list_for_each_entry(context, &client.contexts, list) {
			if (context->handle == fence->context) {
				fence->device = context->device;
				break;
			}
		}
	}
	list_add(&fence->list, &client.fences);
	put64(body, field, address);
	return 0;
}

static void release_fences(unsigned int command, u32 handle)
{
	struct dxg_fence *fence, *next;
	struct dxg_context *context, *ctx_next;

	list_for_each_entry_safe(fence, next, &client.fences, list) {
		if (!command ||
		    (command == 0xc0044719 && fence->device == handle) ||
		    (command == 0xc0044705 && fence->context == handle) ||
		    ((command == 0xc004471b || command == 0xc004471c || command == 0xc004471d) &&
		     fence->handle == handle)) {
			if (current->mm && task_tgid_nr(current) == client.owner)
				vm_munmap(fence->address, PAGE_SIZE);
			list_del(&fence->list);
			kfree(fence);
		}
	}
	list_for_each_entry_safe(context, ctx_next, &client.contexts, list) {
		if (!command ||
		    (command == 0xc0044719 && context->device == handle) ||
		    (command == 0xc0044705 && context->handle == handle)) {
			list_del(&context->list);
			kfree(context);
		}
	}
}

static void free_pin(struct dxg_pin *pin)
{
	unpin_user_pages_dirty_lock(pin->pages, pin->count, true);
	kvfree(pin->pages);
	kfree(pin);
}

static int add_buffer(struct transaction *tx, size_t field, size_t length, bool output)
{
	u64 pointer = get64(tx->request->body, field);
	size_t offset = ALIGN(tx->end, 8);
	struct wire_ref *ref;

	if (!pointer)
		return 0;
	if (tx->count == MAX_REFS || offset > MAX_MESSAGE - sizeof(*tx->request) ||
	    length > MAX_MESSAGE - sizeof(*tx->request) - offset)
		return -E2BIG;
	if (copy_from_user(tx->request->body + offset, u64_to_user_ptr(pointer), length))
		return -EFAULT;
	ref = &tx->refs[tx->count++];
	*ref = (struct wire_ref) {
		.field = field, .offset = offset, .length = length,
		.user = pointer, .output = output,
	};
	put64(tx->request->body, field, offset);
	tx->end = offset + length;
	return 0;
}

static int add_sysmem(struct transaction *tx, size_t item)
{
	u64 address = get64(tx->request->body, item + 8);
	struct vm_area_struct *vma;
	size_t offset = ALIGN(tx->end, 8), count, length;
	struct dxg_pin *pin;
	long pinned;
	unsigned int i;

	if (!address)
		return 0;
	if (address & ~PAGE_MASK || tx->count == MAX_REFS)
		return -EINVAL;
	mmap_read_lock(current->mm);
	vma = find_vma(current->mm, address);
	if (!vma || address < vma->vm_start ||
	    (vma->vm_flags & (VM_READ | VM_WRITE)) != (VM_READ | VM_WRITE)) {
		mmap_read_unlock(current->mm);
		return -EFAULT;
	}
	count = min_t(size_t, (vma->vm_end - address) >> PAGE_SHIFT, (128 << 20) >> PAGE_SHIFT);
	mmap_read_unlock(current->mm);
	length = sizeof(u64) * (count + 1);
	if (!count || offset > MAX_MESSAGE - sizeof(*tx->request) ||
	    length > MAX_MESSAGE - sizeof(*tx->request) - offset)
		return -E2BIG;
	pin = kzalloc(sizeof(*pin), GFP_KERNEL);
	if (!pin)
		return -ENOMEM;
	pin->pages = kvcalloc(count, sizeof(*pin->pages), GFP_KERNEL);
	if (!pin->pages) {
		kfree(pin);
		return -ENOMEM;
	}
	pinned = pin_user_pages_fast(address, count, FOLL_WRITE | FOLL_LONGTERM, pin->pages);
	if (pinned != count) {
		if (pinned > 0)
			unpin_user_pages(pin->pages, pinned);
		kvfree(pin->pages);
		kfree(pin);
		return pinned < 0 ? pinned : -EFAULT;
	}
	pin->count = count;
	put64(tx->request->body, offset, count);
	for (i = 0; i < count; i++)
		put64(tx->request->body, offset + 8 * (i + 1), page_to_phys(pin->pages[i]));
	tx->refs[tx->count++] = (struct wire_ref) {
		.field = item + 8, .offset = offset, .length = length,
		.user = address, .pin = pin, .item = item,
	};
	put64(tx->request->body, item + 8, offset);
	tx->end = offset + length;
	return 0;
}

static int prepare_buffers(struct transaction *tx, unsigned int command)
{
	u8 *body = tx->request->body;
	size_t info, count, i;
	int ret;

	switch (command) {
	case 0xc0104714:
		return add_buffer(tx, 8, (size_t)get32(body, 0) * 20, true);
	case 0xc018473e:
		return add_buffer(tx, 16, (size_t)get32(body, 8) * 20, true);
	case 0xc0184709:
		return add_buffer(tx, 8, get32(body, 16), true);
	case 0xc0284704:
	case 0xc020470d:
		return add_buffer(tx, 16, get32(body, 24), true);
	case 0xc0304718:
		return add_buffer(tx, 16, get32(body, 8), true);
	case 0xc0484706:
		count = get32(body, 44);
		if (!count || count > 64 || !get64(body, 48))
			return -EINVAL;
		ret = add_buffer(tx, 16, get32(body, 24), false);
		if (ret)
			return ret;
		ret = add_buffer(tx, 32, get32(body, 56) & (1 << 16) ? 24 : get32(body, 40), false);
		if (ret)
			return ret;
		ret = add_buffer(tx, 48, count * 96, true);
		if (ret)
			return ret;
		info = get64(body, 48);
		for (i = 0; i < count; i++) {
			size_t item = info + i * 96;
			ret = add_buffer(tx, item + 16, get32(body, item + 24), true);
			if (ret)
				return ret;
			ret = add_sysmem(tx, item);
			if (ret)
				return ret;
		}
		return 0;
	case 0xc0184713:
		return add_buffer(tx, 8, (size_t)get32(body, 16) * 4, false);
	case 0xc030470b:
		ret = add_buffer(tx, 8, (size_t)get32(body, 4) * 4, false);
		if (ret)
			return ret;
		return add_buffer(tx, 16, (size_t)get32(body, 4) * 4, false);
	case 0xc0384734:
		ret = add_buffer(tx, 32, get32(body, 28), false);
		if (ret)
			return ret;
		return add_buffer(tx, 48, (size_t)get32(body, 40) * 4, false);
	case 0xc0184736:
		ret = add_buffer(tx, 8, (size_t)get32(body, 4) * 4, false);
		if (ret)
			return ret;
		return add_buffer(tx, 16, (size_t)get32(body, 4) * 8, false);
	default:
		return 0;
	}
}

static int transfer(struct dxg_packet *request, struct dxg_packet *response, size_t total)
{
	struct scatterlist outgoing, incoming, *sgs[] = {&outgoing, &incoming};
	unsigned int used;
	int ret;

	if (!client.connected)
		return -ENODEV;
	sg_init_one(&outgoing, request, total);
	sg_init_one(&incoming, response, total);
	reinit_completion(&client.completion);
	ret = virtqueue_add_sgs(client.queue, sgs, 1, 1, request, GFP_KERNEL);
	if (ret)
		return ret;
	virtqueue_kick(client.queue);
	wait_for_completion(&client.completion);
	if (!client.connected ||
	    virtqueue_get_buf(client.queue, &used) != request || used != total)
		return -EIO;
	return response->result;
}

static void release_destroyed_pins(struct transaction *tx, unsigned int command)
{
	struct dxg_pin *pin, *next;
	u8 *body = tx->request->body;
	u32 device = get32(body, 0);

	list_for_each_entry_safe(pin, next, &client.pins, list) {
		bool destroy = false;
		if (pin->device != device)
			continue;
		if (command == 0xc0044719)
			destroy = true;
		if (command == 0xc0184713) {
			u32 resource = get32(body, 4);
			u64 offset = get64(body, 8);
			unsigned int i, count = get32(body, 16);
			if (resource && pin->resource == resource)
				destroy = true;
			for (i = 0; offset && i < count; i++)
				if (get32(body, offset + i * 4) == pin->handle)
					destroy = true;
		}
		if (destroy) {
			list_del(&pin->list);
			free_pin(pin);
		}
	}
}

/* Pin ordinary guest RAM once, using the same page-list transport as DXG. */
static long cuda_staging_setup(void __user *user)
{
	struct cuda_staging_user staging;
	struct dxg_packet *request = NULL, *response = NULL;
	struct dxg_pin *pin = NULL;
	const unsigned int count = CUDA_STAGING_SIZE / PAGE_SIZE;
	const size_t size = 8 + CUDA_STAGING_SIZE / CUDA_WIRE_PAGE * 8;
	const size_t total = sizeof(*request) + size;
	unsigned int i, j, index = 0;
	long pinned, ret = -ENOMEM;
	if (copy_from_user(&staging, user, sizeof(staging)))
		return -EFAULT;
	if (!staging.address || staging.address & ~PAGE_MASK || staging.size != CUDA_STAGING_SIZE ||
	    !access_ok(u64_to_user_ptr(staging.address), staging.size))
		return -EINVAL;
	request = kzalloc(total, GFP_KERNEL);
	response = kzalloc(total, GFP_KERNEL);
	pin = kzalloc(sizeof(*pin), GFP_KERNEL);
	if (!request || !response || !pin)
		goto out;
	pin->pages = kvcalloc(count, sizeof(*pin->pages), GFP_KERNEL);
	if (!pin->pages)
		goto out;
	pinned = pin_user_pages_fast(staging.address, count, FOLL_WRITE | FOLL_LONGTERM, pin->pages);
	if (pinned != count) {
		if (pinned > 0)
			pin->count = pinned;
		ret = pinned < 0 ? pinned : -EFAULT;
		goto out;
	}
	pin->count = count;
	request->command = CUDA_STAGING_SETUP;
	request->size = size;
	request->version = REMU_CUDA_VERSION;
	put64(request->body, 0, CUDA_STAGING_SIZE);
	for (i = 0; i < count; i++)
		for (j = 0; j < PAGE_SIZE / CUDA_WIRE_PAGE; j++)
			put64(request->body, 8 + 8 * index++, page_to_phys(pin->pages[i]) + j * CUDA_WIRE_PAGE);
	mutex_lock(&client.lock);
	if (client.owner != task_tgid_nr(current))
		ret = -EPERM;
	else if (client.cuda_pin)
		ret = -EBUSY;
	else {
		/* Keep the pins until file release even if the setup response is lost. */
		client.cuda_pin = pin;
		pin = NULL;
		ret = transfer(request, response, total);
		if (!ret && response->command == request->command && response->size == request->size &&
		    response->version == request->version)
			client.cuda_ready = true;
		else if (!ret)
			ret = -EIO;
		/* Reserve the same DMA-safe buffers for reset even under memory pressure. */
		client.cuda_reset_request = request;
		client.cuda_reset_response = response;
		request = NULL;
		response = NULL;
	}
	mutex_unlock(&client.lock);
out:
	if (pin) {
		if (pin->count)
			free_pin(pin);
		else {
			kvfree(pin->pages);
			kfree(pin);
		}
	}
	kfree(request);
	kfree(response);
	return ret;
}

/* CUDA API control payloads contain no guest pointers. */
static long cuda_ioctl(void __user *user)
{
	struct dxg_packet header, *request, *response;
	size_t total;
	long ret = -ENOMEM;

	if (copy_from_user(&header, user, sizeof(header)))
		return -EFAULT;
	if (header.version != REMU_CUDA_VERSION || header.size > MAX_MESSAGE - sizeof(header))
		return -EINVAL;
	total = sizeof(header) + header.size;
	request = memdup_user(user, total);
	if (IS_ERR(request))
		return PTR_ERR(request);
	response = kzalloc(total, GFP_KERNEL);
	if (!response)
		goto out;
	if (request->size != header.size || request->version != REMU_CUDA_VERSION || !request->command ||
	    request->command == CUDA_STAGING_SETUP) {
		ret = -EINVAL;
		goto out;
	}
	mutex_lock(&client.lock);
	if (client.owner != task_tgid_nr(current) || !client.cuda_ready)
		ret = -EPERM;
	else
		ret = transfer(request, response, total);
	mutex_unlock(&client.lock);
	if (ret >= 0) {
		if (response->size != request->size || response->version != request->version ||
		    response->command != request->command)
			ret = -EIO;
		else if (copy_to_user(user, response, total))
			ret = -EFAULT;
		else
			ret = 0;
	}
out:
	kfree(response);
	kfree(request);
	return ret;
}

static long dxg_ioctl(struct file *file, unsigned int command, unsigned long arg)
{
	struct transaction tx = {0};
	struct dxg_packet *request, *response;
	void __user *user = (void __user *)arg;
	size_t size = _IOC_SIZE(command), offset = 0;
	unsigned int i;
	long ret = -EINVAL;
	if (command == REMU_CUDA_IOCTL)
		return cuda_ioctl(user);
	if (command == REMU_CUDA_STAGING_IOCTL)
		return cuda_staging_setup(user);

	switch (command) {
	case 0xc00c4701:	/* OpenAdapterFromLuid */
	case 0xc0044715:	/* CloseAdapter */
	case 0xc00c4749:	/* IsFeatureEnabled */
	case 0xc0404702:	/* CreateDevice */
	case 0xc0044705:	/* DestroyContext */
	case 0xc0204707:	/* CreatePagingQueue */
	case 0xc0484708:	/* ReserveGpuVirtualAddress */
	case 0xc038470a:	/* QueryVideoMemoryInfo */
	case 0xc0604710:	/* CreateSynchronizationObject */
	case 0xc0044719:	/* DestroyDevice */
	case 0xc004471b:	/* DestroyHwQueue */
	case 0xc004471c:	/* DestroyPagingQueue */
	case 0xc004471d:	/* DestroySynchronizationObject */
	case 0xc0184720:	/* FreeGpuVirtualAddress */
	case 0xc068470c:	/* MapGpuVirtualAddress */
	case 0xc0104714:	/* EnumAdapters2 */
	case 0xc018473e:	/* EnumAdapters3 */
	case 0xc0184709:	/* QueryAdapterInfo */
	case 0xc0284704:	/* CreateContextVirtual */
	case 0xc020470d:	/* Escape */
	case 0xc0304718:	/* CreateHwQueue */
	case 0xc0484706:	/* CreateAllocation */
	case 0xc0184713:	/* DestroyAllocation */
	case 0xc030470b:	/* MakeResident */
	case 0xc0384734:	/* SubmitCommandToHwQueue */
	case 0xc0184736:	/* SubmitWaitForSyncObjectsToHwQueue */
		break;
	default:
		return -ENOTTY;
	}
	request = tx.request = kzalloc(MAX_MESSAGE, GFP_KERNEL);
	response = tx.response = kzalloc(MAX_MESSAGE, GFP_KERNEL);
	tx.refs = kcalloc(MAX_REFS, sizeof(*tx.refs), GFP_KERNEL);
	if (!request || !response || !tx.refs) {
		ret = -ENOMEM;
		goto out;
	}
	if (copy_from_user(request->body, user, size)) {
		ret = -EFAULT;
		goto out;
	}
	tx.end = size;
	ret = prepare_buffers(&tx, command);
	if (ret)
		goto out;
	request->command = command;
	request->size = size;
	request->version = REMU_DXG_VERSION;
	mutex_lock(&client.lock);
	if (client.owner != task_tgid_nr(current)) {
		ret = -EPERM;
		goto unlock;
	}
	ret = transfer(request, response, sizeof(*request) + tx.end);
	if (ret < 0)
		goto unlock;
	if (command == 0xc0284704) {
		struct dxg_context *context = kzalloc(sizeof(*context), GFP_KERNEL);
		if (!context) {
			ret = -ENOMEM;
			goto unlock;
		}
		context->device = get32(response->body, 0);
		context->handle = get32(response->body, 32);
		list_add(&context->list, &client.contexts);
	}
	if (command == 0xc0044705 || command == 0xc0044719 ||
	    command == 0xc004471b || command == 0xc004471c || command == 0xc004471d)
		release_fences(command, get32(request->body, 0));
	if (command == 0xc0184713 || command == 0xc0044719)
		release_destroyed_pins(&tx, command);
	for (i = 0; i < tx.count; i++) {
		struct wire_ref *ref = &tx.refs[i];
		if (ref->pin) {
			ref->pin->device = get32(response->body, 0);
			ref->pin->resource = get32(response->body, 4);
			ref->pin->handle = get32(response->body, ref->item);
			list_add(&ref->pin->list, &client.pins);
			ref->pin = NULL;
		}
		if (get64(response->body, ref->field) != ref->offset) {
			ret = -EIO;
			goto unlock;
		}
		put64(response->body, ref->field, ref->user);
	}
	for (i = 0; i < tx.count; i++) {
		struct wire_ref *ref = &tx.refs[i];
		if (ref->output &&
		    copy_to_user(u64_to_user_ptr(ref->user), response->body + ref->offset, ref->length)) {
			ret = -EFAULT;
			goto unlock;
		}
	}
	switch (command) {
	case 0xc0204707:
		offset = 16;
		break;
	case 0xc0604710:
		offset = 24;
		break;
	case 0xc0304718:
		offset = 32;
		break;
	default:
		offset = 0;
	}
	if (offset) {
		int error = track_fence(response->body, command, offset);
		if (error) {
			ret = error;
			goto unlock;
		}
	}
	if (copy_to_user(user, response->body, size))
		ret = -EFAULT;
unlock:
	mutex_unlock(&client.lock);
out:
	for (i = 0; i < tx.count; i++)
		if (tx.refs[i].pin)
			free_pin(tx.refs[i].pin);
	kfree(tx.refs);
	kfree(request);
	kfree(response);
	return ret;
}

static int dxg_open(struct inode *inode, struct file *file)
{
	int ret = 0;
	mutex_lock(&client.lock);
	if (client.opens && client.owner != task_tgid_nr(current))
		ret = -EBUSY;
	else {
		client.owner = task_tgid_nr(current);
		client.opens++;
	}
	mutex_unlock(&client.lock);
	return ret ? ret : nonseekable_open(inode, file);
}

static int dxg_release(struct inode *inode, struct file *file)
{
	struct dxg_pin *pin, *next;
	mutex_lock(&client.lock);
	if (client.opens && !--client.opens) {
		struct dxg_packet *request = client.cuda_reset_request;
		struct dxg_packet *response = client.cuda_reset_response;
		client.cuda_reset_request = NULL;
		client.cuda_reset_response = NULL;
		if (!request)
			request = kzalloc(sizeof(*request), GFP_KERNEL);
		if (!response)
			response = kzalloc(sizeof(*response), GFP_KERNEL);
		if (request && response) {
			memset(request, 0, sizeof(*request));
			memset(response, 0, sizeof(*response));
			request->version = REMU_DXG_VERSION;
			if (transfer(request, response, sizeof(*request)) < 0 &&
			    client.cuda_pin && client.connected) {
				client.connected = false;
				virtio_reset_device(client.queue->vdev);
			}
		}
		kfree(request);
		kfree(response);
		list_for_each_entry_safe(pin, next, &client.pins, list) {
			list_del(&pin->list);
			free_pin(pin);
		}
		release_fences(0, 0);
		if (client.cuda_pin) {
			free_pin(client.cuda_pin);
			client.cuda_pin = NULL;
		}
		client.cuda_ready = false;
		client.owner = 0;
	}
	mutex_unlock(&client.lock);
	return 0;
}

static const struct file_operations dxg_fops = {
	.owner = THIS_MODULE,
	.open = dxg_open,
	.release = dxg_release,
	.unlocked_ioctl = dxg_ioctl,
};

static int dxg_probe(struct virtio_device *vdev)
{
	int ret;

	client.queue = virtio_find_single_vq(vdev, dxg_complete, "dxg");
	if (IS_ERR(client.queue))
		return PTR_ERR(client.queue);
	client.misc.minor = MISC_DYNAMIC_MINOR;
	client.misc.name = "dxg";
	client.misc.fops = &dxg_fops;
	client.misc.mode = 0600;
	ret = misc_register(&client.misc);
	if (ret) {
		vdev->config->del_vqs(vdev);
		return ret;
	}
	client.connected = true;
	virtio_device_ready(vdev);
	return 0;
}

static void dxg_remove(struct virtio_device *vdev)
{
	misc_deregister(&client.misc);
	mutex_lock(&client.lock);
	client.connected = false;
	virtio_reset_device(vdev);
	vdev->config->del_vqs(vdev);
	mutex_unlock(&client.lock);
}

static const struct virtio_device_id dxg_ids[] = {
	{ REMU_DXG_ID, VIRTIO_DEV_ANY_ID },
	{ 0 },
};
MODULE_DEVICE_TABLE(virtio, dxg_ids);

static struct virtio_driver dxg_driver = {
	.driver.name = "remu_dxg",
	.driver.owner = THIS_MODULE,
	.id_table = dxg_ids,
	.probe = dxg_probe,
	.remove = dxg_remove,
};

static int __init dxg_init(void)
{
	mutex_init(&client.lock);
	INIT_LIST_HEAD(&client.pins);
	INIT_LIST_HEAD(&client.fences);
	INIT_LIST_HEAD(&client.contexts);
	init_completion(&client.completion);
	return register_virtio_driver(&dxg_driver);
}

static void __exit dxg_exit(void)
{
	unregister_virtio_driver(&dxg_driver);
}

module_init(dxg_init);
module_exit(dxg_exit);
MODULE_DESCRIPTION("Experimental REMu DXG VirtIO frontend");
MODULE_LICENSE("GPL");
