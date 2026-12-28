/*
 * RgfxHostedBundleInstall.cpp — Graft-free, MACF-hook-free arm64e boot-time
 * installer for /Library/GPUBundles/reims-graphics.bundle.
 *
 * Under hosted Stambha/WHPX, Stela places the bundle executable's arm64e and
 * arm64 CDHashes into macOS's boot TrustCache (so TXM/AMFI/Sandbox/Library
 * Validation accept the plugin natively with SIP enabled). This file writes
 * the embedded bundle payload into /Library/GPUBundles atomically below the
 * MAC layer (reusing RgfxGateVnop.hpp's live v_op offset proof and VNOP
 * helpers) and tags every file and directory with SF_RESTRICTED and the
 * com.apple.rootless="KernelExtensionManagement" storage class so Metal's
 * gpu_bundle_find_trusted accepts it with SIP fully on.
 */
#if defined(RGFX_HOSTED_ARM64) && RGFX_HOSTED_ARM64 && defined(__arm64e__)

#include "RgfxHostedBundleInstall.hpp"

#include <IOKit/IOLib.h>
#include <IOKit/IOService.h>
#include <kern/thread.h>
#include <libkern/libkern.h>
#include <mach/thread_act.h>
#include <sys/dirent.h>
#include <sys/errno.h>
#include <sys/fcntl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/vnode.h>
#include <sys/vnode_if.h>

#include "RgfxBundlePaths.hpp"
#include "RgfxHostedBundleSizes.h"
#include "RgfxGateVnop.hpp"
#include "rgfx_match.h"
#include "rgfx_tree.h"

extern "C" kern_return_t thread_terminate(thread_t);

extern "C" const uint8_t rgfx_hosted_payload_info_plist[];
extern "C" const uint8_t rgfx_hosted_payload_code_resources[];
extern "C" const uint8_t rgfx_hosted_payload_exec[];

namespace {

using namespace rgfxgate;

struct PayloadFile {
	const char *rel;
	const uint8_t *data;
	size_t size;
	bool is_exec;
	bool is_marker;
};

static const char kContainerPath[] = "/Library/GPUBundles";
static const char kBundlePath[] = "/Library/GPUBundles/reims-graphics.bundle";
static const char kStageSuffix[] = ".new";
static const char kRootlessXattr[] = "com.apple.rootless";
static const char kKextMgmtClass[] = "KernelExtensionManagement";
static const char kExecRel[] = "Contents/MacOS/reims-graphics";
static const char kMarkerRel[] = "Contents/Resources/wire-version-3";

static const char *const kDirs[] = {
    "Contents",
    "Contents/MacOS",
    "Contents/Resources",
    "Contents/_CodeSignature",
};
static constexpr uint32_t kDirCount = sizeof(kDirs) / sizeof(kDirs[0]);

static const PayloadFile kFiles[] = {
    {"Contents/Info.plist", rgfx_hosted_payload_info_plist, kRgfxHostedInfoPlistSize, false, false},
    {"Contents/_CodeSignature/CodeResources", rgfx_hosted_payload_code_resources,
     kRgfxHostedCodeResourcesSize, false, false},
    {kExecRel, rgfx_hosted_payload_exec, kRgfxHostedExecSize, true, false},
    {kMarkerRel, nullptr, 0, false, true},
};
static constexpr uint32_t kFileCount = sizeof(kFiles) / sizeof(kFiles[0]);

static volatile uint32_t gInstallerStarted = 0;

static void joinPath(char *out, size_t cap, const char *a, const char *b)
{
	size_t n = strlcpy(out, a, cap);
	if (n < cap)
		n += strlcpy(out + n, "/", cap - n);
	if (n < cap)
		strlcpy(out + n, b, cap - n);
}

static vnode_t parentAndLeaf(const char *path, uint32_t nameiop, struct componentname *cn,
                             char *leafbuf, size_t leafcap, vfs_context_t ctx)
{
	const char *slash = nullptr;
	for (const char *q = path; *q; q++)
		if (*q == '/')
			slash = q;
	if (slash == nullptr || slash == path)
		return nullptr;
	size_t plen = static_cast<size_t>(slash - path);
	char parent[1024];
	if (plen >= sizeof(parent))
		return nullptr;
	memcpy(parent, path, plen);
	parent[plen] = '\0';
	const char *leaf = slash + 1;
	if (strlcpy(leafbuf, leaf, leafcap) >= leafcap)
		return nullptr;
	vnode_t dvp = nullptr;
	if (vnode_lookup(parent, 0, &dvp, ctx) != 0)
		return nullptr;
	bzero(cn, sizeof(*cn));
	cn->cn_nameiop = nameiop;
	cn->cn_flags = 0;
	cn->cn_pnbuf = leafbuf;
	cn->cn_pnlen = static_cast<int>(strlen(leafbuf));
	cn->cn_nameptr = leafbuf;
	cn->cn_namelen = static_cast<int>(strlen(leafbuf));
	return dvp;
}

static bool ensureDir(const char *path, vfs_context_t ctx)
{
	vnode_t vp = nullptr;
	if (vnode_lookup(path, 0, &vp, ctx) == 0) {
		vnode_put(vp);
		return true;
	}
	char leaf[256];
	struct componentname cn;
	vnode_t dvp = parentAndLeaf(path, CREATE, &cn, leaf, sizeof(leaf), ctx);
	if (dvp == nullptr)
		return false;

	struct vnode_attr va;
	VATTR_INIT(&va);
	VATTR_SET(&va, va_type, VDIR);
	VATTR_SET(&va, va_mode, 0755);
	VATTR_SET(&va, va_uid, 0);
	VATTR_SET(&va, va_gid, 0);

	vnode_t nvp = nullptr;
	int err = rgfxVnopMkdir(dvp, &nvp, &cn, &va, ctx);
	if (nvp != nullptr)
		vnode_put(nvp);
	vnode_put(dvp);
	if (err != 0)
		IOLog("RgfxHostedBundle: mkdir %s failed (%d)\n", path, err);
	return err == 0;
}

static bool fileMatches(const char *path, const uint8_t *expected, size_t expectedSize,
                        vfs_context_t ctx)
{
	vnode_t vp = nullptr;
	if (vnode_open(path, FREAD | O_NOFOLLOW, 0, 0, &vp, ctx) != 0)
		return false;
	bool match = false;
	struct vnode_attr attr;
	VATTR_INIT(&attr);
	VATTR_WANTED(&attr, va_data_size);
	if (vnode_isreg(vp) && vnode_getattr(vp, &attr, ctx) == 0 &&
	    VATTR_IS_SUPPORTED(&attr, va_data_size) && attr.va_data_size == expectedSize) {
		if (expectedSize == 0) {
			match = true;
		} else {
			constexpr size_t kChunk = 65536;
			uint8_t *buf = static_cast<uint8_t *>(IOMalloc(kChunk));
			if (buf != nullptr) {
				match = true;
				for (size_t off = 0; off < expectedSize; off += kChunk) {
					size_t want = expectedSize - off;
					if (want > kChunk)
						want = kChunk;
					int residual = 0;
					int rerr = vn_rdwr(UIO_READ, vp, reinterpret_cast<caddr_t>(buf),
					                   static_cast<int>(want), static_cast<off_t>(off),
					                   UIO_SYSSPACE, 0, vfs_context_ucred(ctx), &residual,
					                   vfs_context_proc(ctx));
					if (rerr != 0 || residual != 0 || memcmp(buf, expected + off, want) != 0) {
						match = false;
						break;
					}
				}
				IOFree(buf, kChunk);
			}
		}
	}
	vnode_close(vp, FREAD, ctx);
	return match;
}

static int writeFileBelowMac(const char *path, const uint8_t *bytes, size_t size, int mode,
                             vfs_context_t ctx)
{
	vnode_t vp = nullptr;
	int error = 0;
	if (vnode_lookup(path, VNODE_LOOKUP_NOFOLLOW, &vp, ctx) == 0) {
		struct vnode_attr va;
		VATTR_INIT(&va);
		VATTR_SET(&va, va_data_size, 0);
		error = vnode_setattr(vp, &va, ctx);
	} else {
		char leaf[256];
		struct componentname cn;
		vnode_t dvp = parentAndLeaf(path, CREATE, &cn, leaf, sizeof(leaf), ctx);
		if (dvp == nullptr) {
			error = ENOENT;
		} else {
			struct vnode_attr va;
			VATTR_INIT(&va);
			VATTR_SET(&va, va_type, VREG);
			VATTR_SET(&va, va_mode, mode);
			VATTR_SET(&va, va_uid, 0);
			VATTR_SET(&va, va_gid, 0);
			error = rgfxVnopCreate(dvp, &vp, &cn, &va, ctx);
			vnode_put(dvp);
		}
	}
	if (error == 0 && vp != nullptr && size > 0) {
		constexpr size_t kChunk = 262144;
		for (size_t off = 0; off < size && error == 0; off += kChunk) {
			size_t chunk = size - off;
			if (chunk > kChunk)
				chunk = kChunk;
			int ioflg = (off + chunk == size) ? IO_SYNC : 0;
			int residual = 0;
			error = vn_rdwr(UIO_WRITE, vp,
			                reinterpret_cast<caddr_t>(const_cast<uint8_t *>(bytes + off)),
			                static_cast<int>(chunk), static_cast<off_t>(off), UIO_SYSSPACE, ioflg,
			                vfs_context_ucred(ctx), &residual, vfs_context_proc(ctx));
			if (error == 0 && residual != 0)
				error = EIO;
		}
	}
	if (vp != nullptr)
		vnode_put(vp);
	return error;
}

static bool writeOne(const char *root, const PayloadFile *f, vfs_context_t ctx)
{
	char path[1024];
	joinPath(path, sizeof(path), root, f->rel);
	int cmode = f->is_exec ? 0755 : 0644;
	int err = writeFileBelowMac(path, f->data, f->size, cmode, ctx);
	if (err != 0)
		IOLog("RgfxHostedBundle: write %s failed (%d)\n", f->rel, err);
	return err == 0;
}

static void tagRootless(const char *path, vfs_context_t ctx)
{
	vnode_t vp = nullptr;
	if (vnode_lookup(path, 0, &vp, ctx) != 0) {
		IOLog("RgfxHostedBundle: tag: %s not found\n", path);
		return;
	}
	uio_t uio = uio_create(1, 0, UIO_SYSSPACE, UIO_WRITE);
	if (uio != nullptr) {
		uio_addiov(uio, reinterpret_cast<user_addr_t>(kKextMgmtClass),
		           sizeof(kKextMgmtClass) - 1);
		int xerr = VNOP_SETXATTR(vp, kRootlessXattr, uio, 0, ctx);
		if (xerr != 0)
			IOLog("RgfxHostedBundle: set rootless class on %s failed (%d)\n", path, xerr);
		uio_free(uio);
	}
	struct vnode_attr va;
	VATTR_INIT(&va);
	VATTR_SET(&va, va_flags, SF_RESTRICTED);
	int ferr = vnode_setattr(vp, &va, ctx);
	if (ferr != 0)
		IOLog("RgfxHostedBundle: set restricted flag on %s failed (%d)\n", path, ferr);
	vnode_put(vp);
}

static void tagTree(const char *root, vfs_context_t ctx)
{
	char p[1024];
	for (uint32_t i = 0; i < kFileCount; i++) {
		joinPath(p, sizeof(p), root, kFiles[i].rel);
		tagRootless(p, ctx);
	}
	for (uint32_t i = kDirCount; i-- > 0;) {
		joinPath(p, sizeof(p), root, kDirs[i]);
		tagRootless(p, ctx);
	}
	tagRootless(root, ctx);
}

static bool bundleTagged(vfs_context_t ctx)
{
	vnode_t vp = nullptr;
	if (vnode_lookup(kBundlePath, 0, &vp, ctx) != 0)
		return false;
	struct vnode_attr va;
	VATTR_INIT(&va);
	VATTR_WANTED(&va, va_flags);
	bool restricted = vnode_getattr(vp, &va, ctx) == 0 && VATTR_IS_SUPPORTED(&va, va_flags) &&
	                  (va.va_flags & SF_RESTRICTED) != 0;
	bool classed = false;
	char cls[64];
	uio_t uio = uio_create(1, 0, UIO_SYSSPACE, UIO_READ);
	if (uio != nullptr) {
		uio_addiov(uio, reinterpret_cast<user_addr_t>(cls), sizeof(cls));
		size_t xsz = 0;
		if (VNOP_GETXATTR(vp, kRootlessXattr, uio, &xsz, 0, ctx) == 0) {
			size_t got = sizeof(cls) - static_cast<size_t>(uio_resid(uio));
			classed = got == sizeof(kKextMgmtClass) - 1 &&
			          memcmp(cls, kKextMgmtClass, got) == 0;
		}
		uio_free(uio);
	}
	vnode_put(vp);
	return restricted && classed;
}

static void clearRootless(const char *path, vfs_context_t ctx)
{
	vnode_t vp = nullptr;
	if (vnode_lookup(path, VNODE_LOOKUP_NOFOLLOW, &vp, ctx) != 0)
		return;
	rgfxVnopRemovexattr(vp, kRootlessXattr, 0, ctx);
	struct vnode_attr va;
	VATTR_INIT(&va);
	VATTR_SET(&va, va_flags, 0);
	vnode_setattr(vp, &va, ctx);
	vnode_put(vp);
}

static void removeFile(const char *path, vfs_context_t ctx)
{
	vnode_t vp = nullptr;
	if (vnode_lookup(path, VNODE_LOOKUP_NOFOLLOW, &vp, ctx) != 0)
		return;
	char leaf[256];
	struct componentname cn;
	vnode_t dvp = parentAndLeaf(path, DELETE, &cn, leaf, sizeof(leaf), ctx);
	if (dvp != nullptr) {
		rgfxVnopRemove(dvp, vp, &cn, 0, ctx);
		vnode_put(dvp);
	}
	vnode_put(vp);
}

static void removeDir(const char *path, vfs_context_t ctx)
{
	vnode_t vp = nullptr;
	if (vnode_lookup(path, VNODE_LOOKUP_NOFOLLOW, &vp, ctx) != 0)
		return;
	char leaf[256];
	struct componentname cn;
	vnode_t dvp = parentAndLeaf(path, DELETE, &cn, leaf, sizeof(leaf), ctx);
	if (dvp != nullptr) {
		rgfxVnopRmdir(dvp, vp, &cn, ctx);
		vnode_put(dvp);
	}
	vnode_put(vp);
}

static void renameIdentity(vnode_t vp, vnode_t olddvp, const char *oldleaf, vnode_t newdvp,
                           const char *newleaf)
{
	int flags = 0;
	if (!rgfx_streq(oldleaf, newleaf))
		flags |= VNODE_UPDATE_NAME;
	if (olddvp != newdvp)
		flags |= VNODE_UPDATE_PARENT;
	if (flags != 0)
		vnode_update_identity(vp, newdvp, newleaf, static_cast<int>(strlen(newleaf)), 0, flags);
}

static bool renameNode(const char *from, const char *to, bool swap, vfs_context_t ctx)
{
	vnode_t fvp = nullptr;
	if (vnode_lookup(from, 0, &fvp, ctx) != 0)
		return false;
	vnode_t tvp = nullptr;
	if (vnode_lookup(to, 0, &tvp, ctx) != 0)
		tvp = nullptr;
	bool ok = false;
	if (!(swap && tvp == nullptr)) {
		char fleaf[256], tleaf[256];
		struct componentname fcn, tcn;
		vnode_t fdvp = parentAndLeaf(from, RENAME, &fcn, fleaf, sizeof(fleaf), ctx);
		vnode_t tdvp = parentAndLeaf(to, RENAME, &tcn, tleaf, sizeof(tleaf), ctx);
		if (fdvp != nullptr && tdvp != nullptr) {
			int err = swap ? rgfxVnopRenamex(fdvp, fvp, &fcn, tdvp, tvp, &tcn, VFS_RENAME_SWAP, ctx)
			               : rgfxVnopRename(fdvp, fvp, &fcn, tdvp, tvp, &tcn, ctx);
			ok = (err == 0);
			if (!ok)
				IOLog("RgfxHostedBundle: rename %s -> %s failed (%d)\n", from, to, err);
			if (ok) {
				renameIdentity(fvp, fdvp, fleaf, tdvp, tleaf);
				if (swap)
					renameIdentity(tvp, tdvp, tleaf, fdvp, fleaf);
			}
		}
		if (tdvp != nullptr)
			vnode_put(tdvp);
		if (fdvp != nullptr)
			vnode_put(fdvp);
	}
	if (tvp != nullptr)
		vnode_put(tvp);
	vnode_put(fvp);
	return ok;
}

struct KernelTree {
	vfs_context_t ctx;
	uint8_t *buf;
	size_t cap;

	RgfxNodeKind kind(const char *path)
	{
		vnode_t vp = nullptr;
		if (vnode_lookup(path, VNODE_LOOKUP_NOFOLLOW, &vp, ctx) != 0)
			return kRgfxNodeAbsent;
		const RgfxNodeKind k = vnode_isdir(vp) ? kRgfxNodeDir : kRgfxNodeFile;
		vnode_put(vp);
		return k;
	}

	bool first(const char *dir, char *name, size_t namecap)
	{
		vnode_t vp = nullptr;
		if (vnode_open(dir, FREAD, 0, VNODE_LOOKUP_NOFOLLOW, &vp, ctx) != 0)
			return false;
		bool found = false;
		uio_t uio = uio_create(1, 0, UIO_SYSSPACE, UIO_READ);
		off_t offset = 0;
		for (int reads = 0; uio != nullptr && reads < 64; reads++) {
			uio_reset(uio, offset, UIO_SYSSPACE, UIO_READ);
			uio_addiov(uio, reinterpret_cast<user_addr_t>(buf), cap);
			int eof = 0, count = 0;
			if (rgfxVnopReaddir(vp, uio, VNODE_READDIR_EXTENDED, &eof, &count, ctx) != 0)
				break;
			const size_t got = cap - static_cast<size_t>(uio_resid(uio));
			size_t pos = 0;
			const char *n = nullptr;
			size_t nl = 0;
			if (rgfx_dir_next<struct direntry>(buf, got, &pos, &n, &nl)) {
				if (nl < namecap) {
					memcpy(name, n, nl);
					name[nl] = '\0';
					found = true;
				}
				break;
			}
			if (eof || got == 0)
				break;
			offset = uio_offset(uio);
		}
		if (uio != nullptr)
			uio_free(uio);
		vnode_close(vp, FREAD, ctx);
		return found;
	}

	void remove(const char *path, RgfxNodeKind kind)
	{
		clearRootless(path, ctx);
		if (kind == kRgfxNodeDir)
			removeDir(path, ctx);
		else
			removeFile(path, ctx);
	}
};

static void removeTree(const char *root, vfs_context_t ctx)
{
	vnode_t vp = nullptr;
	if (vnode_lookup(root, VNODE_LOOKUP_NOFOLLOW, &vp, ctx) != 0)
		return;
	vnode_put(vp);
	struct Scratch {
		char path[1024];
		uint8_t records[2048];
	};
	Scratch *s = static_cast<Scratch *>(IOMalloc(sizeof(Scratch)));
	if (s == nullptr) {
		IOLog("RgfxHostedBundle: no memory to remove %s\n", root);
		return;
	}
	if (strlcpy(s->path, root, sizeof(s->path)) < sizeof(s->path)) {
		KernelTree fs = {ctx, s->records, sizeof(s->records)};
		if (!rgfx_tree_remove(fs, s->path, sizeof(s->path)))
			IOLog("RgfxHostedBundle: %s could not be removed whole\n", root);
	}
	IOFree(s, sizeof(Scratch));
}

static bool installNeeded(vfs_context_t ctx)
{
	char p[1024];
	for (uint32_t i = 0; i < kFileCount; i++) {
		joinPath(p, sizeof(p), kBundlePath, kFiles[i].rel);
		if (!fileMatches(p, kFiles[i].data, kFiles[i].size, ctx))
			return true;
	}
	return false;
}

static bool stageTree(const char *root, vfs_context_t ctx)
{
	if (!ensureDir(root, ctx))
		return false;
	char p[1024];
	for (uint32_t i = 0; i < kDirCount; i++) {
		joinPath(p, sizeof(p), root, kDirs[i]);
		if (!ensureDir(p, ctx))
			return false;
	}
	bool ok = true;
	for (uint32_t i = 0; ok && i < kFileCount; i++)
		if (!kFiles[i].is_exec && !kFiles[i].is_marker)
			ok = writeOne(root, &kFiles[i], ctx);
	for (uint32_t i = 0; ok && i < kFileCount; i++)
		if (kFiles[i].is_exec)
			ok = writeOne(root, &kFiles[i], ctx);
	for (uint32_t i = 0; ok && i < kFileCount; i++)
		if (kFiles[i].is_marker)
			ok = writeOne(root, &kFiles[i], ctx);
	return ok;
}

static bool installBundle(vfs_context_t ctx)
{
	char stageRoot[1024];
	if (!rgfx_sibling_path(kBundlePath, kStageSuffix, stageRoot, sizeof(stageRoot))) {
		IOLog("RgfxHostedBundle: staging path too long\n");
		return false;
	}
	bool ok = ensureDir(kContainerPath, ctx);
	removeTree(stageRoot, ctx);
	if (ok)
		ok = stageTree(stageRoot, ctx);
	if (ok)
		tagTree(stageRoot, ctx);
	if (ok) {
		vnode_t live = nullptr;
		bool haveLive = vnode_lookup(kBundlePath, 0, &live, ctx) == 0;
		if (haveLive)
			vnode_put(live);
		ok = renameNode(stageRoot, kBundlePath, haveLive, ctx);
	}
	removeTree(stageRoot, ctx);
	tagRootless(kContainerPath, ctx);
	return ok;
}

static void publishPass(bool done)
{
	IOService::publishResource(kRgfxGateInstallDoneKey, done ? kOSBooleanTrue : kOSBooleanFalse);
}

static void doInstall()
{
	vfs_context_t ctx = vfs_context_create(nullptr);
	if (ctx == nullptr) {
		IOLog("RgfxHostedBundle: no VFS context\n");
		return;
	}
	{
		vnode_t root = nullptr;
		const char *why = "no root vnode";
		bool ready = vnode_lookup("/", 0, &root, ctx) == 0 &&
		             rgfxVnopInstallReady(root, ctx, &why);
		if (root != nullptr)
			vnode_put(root);
		if (!ready) {
			IOLog("RgfxHostedBundle: vnode op vector unverified (%s); no install\n", why);
			vfs_context_rele(ctx);
			return;
		}
	}

	const bool needWrite = installNeeded(ctx);
	const bool tagged = bundleTagged(ctx);
	if (!needWrite && tagged) {
		IOLog("RgfxHostedBundle: bundle current and tagged; no install\n");
		vfs_context_rele(ctx);
		return;
	}

	bool ok = false;
	if (needWrite) {
		ok = installBundle(ctx);
	} else {
		ensureDir(kContainerPath, ctx);
		tagTree(kBundlePath, ctx);
		tagRootless(kContainerPath, ctx);
		ok = true;
	}
	vfs_context_rele(ctx);
	IOLog("RgfxHostedBundle: bundle %s %s (exec=%zu bytes)\n", needWrite ? "install" : "tag",
	      ok ? "complete" : "FAILED", kRgfxHostedExecSize);
}

static void installEntry(void *, wait_result_t)
{
	vfs_context_t ctx = nullptr;
	bool ready = false;
	bool loggedReadOnly = false;
	for (int i = 0; i < 1200; i++) {
		IOSleep(100);
		if (!ctx) {
			IOService *resources = IOService::getResourceService();
			if (!resources || !resources->getProperty("IOBSD"))
				continue;
			ctx = vfs_context_create(nullptr);
		}
		vnode_t vp = nullptr;
		if (ctx && vnode_lookup("/Library/Preferences", 0, &vp, ctx) == 0) {
			mount_t mp = vnode_mount(vp);
			bool ro = (mp == nullptr) || (vfs_isrdonly(mp) != 0);
			vnode_put(vp);
			if (!ro) {
				ready = true;
				break;
			}
			if (!loggedReadOnly) {
				loggedReadOnly = true;
				IOLog("RgfxHostedBundle: /Library/Preferences is read-only; waiting for writable Data volume\n");
			}
		}
	}
	if (ctx != nullptr)
		vfs_context_rele(ctx);

	if (ready)
		doInstall();
	else
		IOLog("RgfxHostedBundle: writable Data volume never appeared; no install\n");

	publishPass(true);
	thread_terminate(current_thread());
}

} // namespace

void rgfxStartHostedBundleInstaller()
{
	if (__atomic_exchange_n(&gInstallerStarted, 1, __ATOMIC_ACQ_REL) != 0)
		return;
	publishPass(false);
	thread_t t = nullptr;
	if (kernel_thread_start(installEntry, nullptr, &t) == KERN_SUCCESS) {
		thread_deallocate(t);
		IOLog("RgfxHostedBundle: installer thread started (exec=%zu bytes)\n", kRgfxHostedExecSize);
	} else {
		IOLog("RgfxHostedBundle: could not start installer thread\n");
		publishPass(true);
	}
}

#endif
