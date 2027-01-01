/*
 * Verbatim line range from Linux v7.3.8 fs/fuse/fuse_i.h, which the fcvm guest kernels pin:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.8/fs/fuse/fuse_i.h
 * Complete source SHA256: a8f2bc9e0b155f9a5226f8cc2ad045771e7540dd8acf8caea98ba8cbb5cb23b6
 * Lines 102-239.
 * tests/test_kernel_patch_invariants.rs applies
 * kernel/patches-default/0002-fuse-trust-server-attributes-without-writers.patch to this
 * file and does not compile it: the harness has a struct fuse_inode of its own.
 */

struct fuse_inode {
	/** @inode: Inode data */
	struct inode inode;

	/**
	 * @nodeid: Unique ID, which identifies the inode between userspace
	 * and kernel
	 */
	u64 nodeid;

	/** @nlookup: Number of lookups on this inode */
	u64 nlookup;

	/** @forget: The request used for sending the FORGET message */
	struct fuse_forget_link *forget;

	/** @i_time: Time in jiffies until the file attributes are valid */
	u64 i_time;

	/** @inval_mask: Which attributes are invalid */
	u32 inval_mask;

	/**
	 * @orig_i_mode: The sticky bit in inode->i_mode may have been removed,
	 * so preserve the original mode
	 */
	umode_t orig_i_mode;

	/** @i_btime: Cache birthtime */
	struct timespec64 i_btime;

	/** @orig_ino: 64-bit inode number */
	u64 orig_ino;

	/** @attr_version: Version of last attribute change */
	u64 attr_version;

	union {
		/* read/write io cache (regular file only) */
		struct {
			/**
			 * @write_files: Files usable in writepage.
			 * Protected by fi->lock
			 */
			struct list_head write_files;

			/**
			 * @queued_writes: Writepages pending on truncate or
			 * fsync
			 */
			struct list_head queued_writes;

			/**
			 * @writectr: Number of sent writes, a negative bias
			 * (FUSE_NOWRITE) means more writes are blocked
			 */
			int writectr;

			/** @iocachectr: Number of files/maps using page cache */
			int iocachectr;

			/** @page_waitq: Waitq for writepage completion */
			wait_queue_head_t page_waitq;

			/** @direct_io_waitq: waitq for direct-io completion */
			wait_queue_head_t direct_io_waitq;
		};

		/** @rdc: readdir cache (directory only) */
		struct {
			/** @cached: true if fully cached */
			bool cached;

			/** @size: size of cache */
			loff_t size;

			/**
			 * @pos: position at end of cache (position of next
			 * entry)
			 */
			loff_t pos;

			/** @version: version of the cache */
			u64 version;

			/**
			 * @mtime: modification time of directory when cache was
			 * started
			 */
			struct timespec64 mtime;

			/**
			 * @epoch: epoch of fc when cache was started
			 */
			int epoch;

			/**
			 * @iversion: iversion of directory when cache was
			 * started
			 */
			u64 iversion;

			/** @lock: protects above fields */
			spinlock_t lock;
		} rdc;
	};

	/** @state: Miscellaneous bits describing inode state */
	unsigned long state;

	/**
	 * @mutex: Lock for serializing lookup and readdir for back
	 * compatibility
	 */
	struct mutex mutex;

	/** @lock: Lock to protect write-related fields */
	spinlock_t lock;

#ifdef CONFIG_FUSE_DAX
	/**
	 * @dax: Dax specific inode data
	 */
	struct fuse_inode_dax *dax;
#endif
	/** @submount_lookup: Submount specific lookup tracking */
	struct fuse_submount_lookup *submount_lookup;
#ifdef CONFIG_FUSE_PASSTHROUGH
	/** @fb: Reference to backing file in passthrough mode */
	struct fuse_backing *fb;
#endif

	/**
	 * @cached_i_blkbits: The underlying inode->i_blkbits value will not
	 * be modified, so preserve the blocksize specified by the server.
	 */
	u8 cached_i_blkbits;
};
