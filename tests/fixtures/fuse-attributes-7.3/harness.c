/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * Runs what the 7.3 FUSE client does with the attributes in a reply,
 * fuse_change_attributes() (fs/fuse/inode.c), and with the last close of a
 * writer, fuse_prepare_release() (fs/fuse/file.c), each the release's own text,
 * with or without
 * kernel/patches-default/0002-fuse-trust-server-attributes-without-writers.patch
 * applied. The excerpts are included below, after stubs for what they need and
 * do not define.
 *
 * stat() asks the server and then fills its answer from the same struct
 * fuse_attr that fuse_change_attributes() was given (fuse_do_getattr(),
 * fs/fuse/dir.c). So each row checks two sizes: the inode's, and the one that
 * is left in the reply, which the caller of stat() gets.
 *
 *   matrix   every row; exits 1 naming each row with a wrong size.
 */
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>

typedef uint64_t u64;
typedef uint32_t u32;
#define loff_t long long
typedef long long ll;
#define timespec64 timespec

#define STATX_MTIME 0x40U
#define STATX_CTIME 0x80U
#define STATX_SIZE 0x200U
#define FUSE_I_SIZE_UNSTABLE 0

/* Nothing here runs at the same time as anything else: a row is an order of calls. */
typedef struct { int held; } spinlock_t;
#define spin_lock(l) ((l)->held++)
#define spin_unlock(l) ((l)->held--)
#define likely(x) (x)
#define IS_ENABLED(x) 0

struct list_head { struct list_head *next, *prev; };
static void INIT_LIST_HEAD(struct list_head *h) { h->next = h->prev = h; }
static bool list_empty(const struct list_head *h) { return h->next == h; }
static void list_add(struct list_head *n, struct list_head *h)
{
	n->next = h->next; n->prev = h; h->next->prev = n; h->next = n;
}
static void list_del(struct list_head *n) { n->prev->next = n->next; n->next->prev = n->prev; }
static __attribute__((unused)) void list_del_init(struct list_head *n) { list_del(n); INIT_LIST_HEAD(n); }

struct address_space { int invalidated, truncated; };
struct inode {
	mode_t i_mode;
	loff_t i_size;
	struct timespec i_mtime, i_ctime;
	struct address_space *i_mapping, i_data;
};
struct fuse_attr { u64 size, mtime, ctime; u32 mtimensec, ctimensec, flags; };
struct fuse_statx { int unused; };
struct rb_node { int unused; };
struct fuse_conn {
	spinlock_t lock;
	u64 attr_version;
	int polled_files;
	bool writeback_cache, explicit_inval_data, auto_inval_data;
};
struct fuse_inode {
	struct inode inode;
	spinlock_t lock;
	u64 attr_version;
	unsigned long state;
	struct list_head write_files;
	u64 writers_gone_version;
};
struct fuse_mount { struct fuse_conn *fc; };
struct fuse_release_in { u64 fh; u32 flags; };
struct fuse_release_args {
	struct {
		int in_numargs, opcode;
		u64 nodeid;
		bool force, nocreds;
		struct { size_t size; const void *value; } in_args[1];
	} args;
	struct fuse_release_in inarg;
	struct inode *inode;
};
union fuse_file_args { struct fuse_release_args release_args; };
struct fuse_file {
	struct fuse_mount *fm;
	union fuse_file_args *args;
	u64 fh, nodeid;
	struct list_head write_entry;
	struct rb_node polled_node;
	int poll_wait;
};

static struct fuse_conn conn;
static struct fuse_conn *get_fuse_conn(struct inode *inode) { (void)inode; return &conn; }
static struct fuse_inode *get_fuse_inode(struct inode *inode)
{
	return (struct fuse_inode *)((char *)inode - offsetof(struct fuse_inode, inode));
}
#define atomic64_inc_return(v) (++*(v))
#define test_bit(bit, word) (!!(*(word) & (1UL << (bit))))
#define i_size_read(inode) ((inode)->i_size)
#define i_size_write(inode, size) ((inode)->i_size = (size))
#define inode_get_mtime(inode) ((inode)->i_mtime)
#define inode_get_mtime_sec(inode) ((inode)->i_mtime.tv_sec)
#define inode_get_mtime_nsec(inode) ((inode)->i_mtime.tv_nsec)
#define inode_get_ctime_sec(inode) ((inode)->i_ctime.tv_sec)
#define inode_get_ctime_nsec(inode) ((inode)->i_ctime.tv_nsec)
#define timespec64_equal(a, b) ((a)->tv_sec == (b)->tv_sec && (a)->tv_nsec == (b)->tv_nsec)
#define truncate_pagecache(inode, size) ((void)(size), (inode)->i_mapping->truncated++)
#define invalidate_inode_pages2(mapping) ((mapping)->invalidated++)
#define fuse_dax_dontcache(inode, flags) ((void)(flags))
#define fuse_file_passthrough(ff) ((void)(ff), false)
#define fuse_inode_backing(fi) (fi)
#define fuse_passthrough_release(ff, fb) ((void)(fb))
#define RB_EMPTY_NODE(node) ((void)(node), true)
#define rb_erase(node, root) ((void)(root))
#define wake_up_interruptible_all(q) ((void)(q))
#define igrab(inode) (inode)

/* What the release's own does with the fields the rows look at. */
static void fuse_change_attributes_common(struct inode *inode, struct fuse_attr *attr,
					  struct fuse_statx *sx, u64 attr_valid,
					  u32 cache_mask, u64 evict_ctr)
{
	(void)sx; (void)attr_valid; (void)evict_ctr;
	get_fuse_inode(inode)->attr_version = atomic64_inc_return(&conn.attr_version);
	if (!(cache_mask & STATX_MTIME))
		inode->i_mtime = (struct timespec){ attr->mtime, attr->mtimensec };
	if (!(cache_mask & STATX_CTIME))
		inode->i_ctime = (struct timespec){ attr->ctime, attr->ctimensec };
}

#include "fs/fuse/inode.c"
#include "fs/fuse/file.c"

static struct fuse_inode fi;
static struct fuse_mount mount = { .fc = &conn };
static union fuse_file_args args;
static struct fuse_file writer = { .fm = &mount, .args = &args };
static int failures;

static void start(bool writeback_cache, u64 size)
{
	memset(&fi, 0, sizeof(fi));
	conn = (struct fuse_conn){ .writeback_cache = writeback_cache, .attr_version = 1,
				   .auto_inval_data = true };
	INIT_LIST_HEAD(&fi.write_files);
	fi.inode.i_mode = S_IFREG | 0644;
	fi.inode.i_size = size;
	fi.inode.i_mtime.tv_sec = fi.inode.i_ctime.tv_sec = 100;
	fi.inode.i_mapping = &fi.inode.i_data;
}

/* open for writing, and a write() that has returned: its data is in the page cache only */
static void open_and_write(u64 size)
{
	list_add(&writer.write_entry, &fi.write_files);
	fi.inode.i_size = size;
	fi.inode.i_mtime.tv_sec = fi.inode.i_ctime.tv_sec = 200;
}

static void close_writer(void)
{
	fuse_prepare_release(&fi, &writer, 0, 0, true);
}

static void reply(const char *row, u64 asked_at, u64 size, u64 mtime, ll inode_size, ll stat_size,
		  ll stat_mtime)
{
	struct fuse_attr attr = { .size = size, .mtime = mtime, .ctime = mtime };

	fuse_change_attributes(&fi.inode, &attr, NULL, 0, asked_at);
	if (fi.inode.i_size != inode_size || (ll)attr.size != stat_size ||
	    (ll)attr.mtime != stat_mtime || (ll)attr.ctime != stat_mtime || fi.lock.held) {
		fprintf(stderr, "%s: inode size %lld (want %lld), stat() size %lld (want %lld), "
			"stat() mtime %lld and ctime %lld (want %lld), lock %d\n", row,
			(ll)fi.inode.i_size, inode_size, (ll)attr.size, stat_size, (ll)attr.mtime,
			(ll)attr.ctime, stat_mtime, fi.lock.held);
		failures++;
	}
}

int main(int argc, char **argv)
{
	u64 asked;

	if (argc != 2 || strcmp(argv[1], "matrix"))
		return 2;

	start(true, 10);
	open_and_write(50);
	asked = conn.attr_version;
	close_writer();
	reply("a stat() asked before the last writer's close, answered after it", asked, 10, 100,
	      50, 50, 200);

	start(true, 10);
	open_and_write(50);
	reply("a stat() while a writer has the file open", conn.attr_version, 10, 100, 50, 50, 200);

	start(true, 10);
	open_and_write(50);
	close_writer();
	reply("a stat() asked after the close, of a file the host has changed since",
	      conn.attr_version, 70, 300, 70, 70, 300);

	start(true, 10);
	reply("a stat() of a file the host has changed, with no writer", conn.attr_version, 70, 300,
	      70, 70, 300);

	/* what fuse_reverse_inval_inode() does before the server answers with the change it saw */
	start(true, 10);
	asked = conn.attr_version;
	fi.attr_version = ++conn.attr_version;
	reply("a stat() that made the server see a host change and invalidate the inode", asked, 10,
	      300, 10, 10, 300);

	start(false, 10);
	asked = conn.attr_version;
	fi.attr_version = ++conn.attr_version;
	reply("an old reply without the writeback cache", asked, 70, 300, 10, 70, 300);

	return failures ? 1 : 0;
}
