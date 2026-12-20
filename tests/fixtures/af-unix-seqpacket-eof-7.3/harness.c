/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * Runs the 7.3 receive of a SOCK_SEQPACKET unix socket: __unix_dgram_recvmsg()
 * from net/unix/af_unix.c and the queue look and wait it calls from
 * net/core/datagram.c, each the release's own text, with or without
 * kernel/patches-default-7.3/0002-af_unix-read-a-seqpacket-message-queued-before-the-peer-closed.patch
 * applied. The excerpts are included below, after the stubs for what they need
 * and do not define.
 *
 * The peer does what unix_dgram_sendmsg() and unix_release_sock() do to the
 * receiver: queue a message under the receiver's state lock, then, closing, set
 * its sk_shutdown to SHUTDOWN_MASK under the same lock. The race of fcvm #2447
 * runs the peer's send and close while the reader is between its look at the
 * queue, which found it empty, and its look at sk_shutdown: here, as the reader
 * releases its iolock. podman exec reads conmon's attach socket that way, and
 * the command's output was lost behind a read that returned 0.
 *
 *   matrix   every row; exits 1 naming each row whose reads are wrong.
 */
#include <errno.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t u32;
typedef uint32_t __u32;

#define unlikely(x) (x)
#define likely(x) (x)
#define READ_ONCE(x) (*(volatile __typeof__(x) *)&(x))
#define WRITE_ONCE(x, v) (*(volatile __typeof__(x) *)&(x) = (v))
#define EXPORT_SYMBOL(sym)
#define ERR_PTR(e) ((void *)(intptr_t)(e))
#define PTR_ERR(p) ((long)(intptr_t)(p))
#define IS_ERR(p) ((uintptr_t)(p) >= (uintptr_t)-4095)

#define SOCK_STREAM 1
#define SOCK_SEQPACKET 5
#define RCV_SHUTDOWN 1
#define SEND_SHUTDOWN 2
#define SHUTDOWN_MASK 3
#define TCP_ESTABLISHED 1
#define TCP_CLOSE 7
#define TCP_LISTEN 10
#define TASK_INTERRUPTIBLE 1
#define MSG_OOB 0x1
#define MSG_PEEK 0x2
#define MSG_TRUNC 0x20
#define MSG_DONTWAIT 0x40
#define SOCK_RCVTSTAMP 1

/* A lock the harness checks: never taken twice, never left held. */
typedef struct {
	int held;
} spinlock_t;

static void lock(spinlock_t *l)
{
	if (l->held) {
		fprintf(stderr, "a lock was taken while held\n");
		abort();
	}
	l->held = 1;
}

static void unlock(spinlock_t *l)
{
	if (!l->held) {
		fprintf(stderr, "a lock was released while free\n");
		abort();
	}
	l->held = 0;
}

#define spin_lock_irqsave(l, flags) ((void)(flags), lock(l))
#define spin_unlock_irqrestore(l, flags) ((void)(flags), unlock(l))

typedef struct {
	int refs;
} refcount_t;

static void refcount_inc(refcount_t *r)
{
	r->refs++;
}

struct unix_skb_parms {
	void *fp;
};

/* next and prev first, as in the kernel, so a queue head walks as an skb. */
struct sk_buff {
	struct sk_buff *next;
	struct sk_buff *prev;
	unsigned int len;
	int peeked;
	refcount_t users;
	struct unix_skb_parms cb;
	char data[64];
};

#define UNIXCB(skb) ((skb)->cb)

struct sk_buff_head {
	struct sk_buff *next;
	struct sk_buff *prev;
	__u32 qlen;
	spinlock_t lock;
};

#define skb_queue_walk(queue, skb) \
	for (skb = (queue)->next; skb != (struct sk_buff *)(queue); skb = skb->next)

static void __skb_unlink(struct sk_buff *skb, struct sk_buff_head *list)
{
	struct sk_buff *next = skb->next, *prev = skb->prev;

	list->qlen--;
	next->prev = prev;
	prev->next = next;
	skb->next = skb->prev = NULL;
}

static void skb_queue_tail(struct sk_buff_head *list, struct sk_buff *skb)
{
	unsigned long flags = 0;

	spin_lock_irqsave(&list->lock, flags);
	skb->next = (struct sk_buff *)list;
	skb->prev = list->prev;
	list->prev->next = skb;
	list->prev = skb;
	list->qlen++;
	spin_unlock_irqrestore(&list->lock, flags);
}

/* Every message here has a length, so a peek never has to mark one. */
static struct sk_buff *skb_set_peeked(struct sk_buff *skb)
{
	skb->peeked = 1;
	return skb;
}

typedef struct wait_queue_entry {
	int (*func)(struct wait_queue_entry *wait, unsigned int mode, int sync, void *key);
} wait_queue_entry_t;

#define DEFINE_WAIT_FUNC(name, function) wait_queue_entry_t name = { .func = function }

struct wait_queue_head {
	int sleepers;
};

struct socket;

struct sock {
	int sk_type;
	unsigned char sk_shutdown;
	int sk_err;
	int sk_state;
	int sk_peek_off;
	long sk_rcvtimeo;
	struct sk_buff_head sk_receive_queue;
	struct socket *sk_socket;
	struct wait_queue_head wq;
};

struct mutex {
	int held;
};

struct unix_sock {
	struct sock sk;
	struct mutex iolock;
	struct wait_queue_head peer_wait;
	spinlock_t lock;
};

#define unix_sk(ptr) ((struct unix_sock *)(ptr))
#define unix_state_lock(s) lock(&unix_sk(s)->lock)
#define unix_state_unlock(s) unlock(&unix_sk(s)->lock)

struct socket {
	struct sock *sk;
};

struct msghdr {
	void *msg_name;
	int msg_namelen;
	unsigned int msg_flags;
	char *buf;
};

struct scm_cookie {
	int unused;
};

static int receiver_wake_function(wait_queue_entry_t *wait, unsigned int mode, int sync,
				  void *key)
{
	return 0;
}

static struct wait_queue_head *sk_sleep(struct sock *sk)
{
	return &sk->wq;
}

static int sock_error(struct sock *sk)
{
	int err = sk->sk_err;

	if (!err)
		return 0;
	sk->sk_err = 0;
	return -err;
}

static long sock_rcvtimeo(const struct sock *sk, bool noblock)
{
	return noblock ? 0 : sk->sk_rcvtimeo;
}

static int sk_peek_offset(const struct sock *sk, int flags)
{
	if (unlikely(flags & MSG_PEEK))
		return READ_ONCE(sk->sk_peek_off);
	return 0;
}

#define sk_can_busy_loop(sk) false
#define sk_busy_loop(sk, nonblock) ((void)0)
#define current NULL
#define signal_pending(task) 0
#define sock_intr_errno(timeo) (-EINTR)
#define prepare_to_wait_exclusive(q, wait, state) ((void)(wait))
#define finish_wait(q, wait) ((void)0)
#define scm_stat_del(sk, skb) ((void)0)
#define wq_has_sleeper(wq) false
#define wake_up_interruptible_sync_poll(...) ((void)0)
#define unix_copy_addr(msg, sk) ((void)0)
#define BPF_CGROUP_RUN_PROG_UNIX_RECVMSG_LOCK(...) ((void)0)
#define sock_flag(sk, flag) false
#define __sock_recv_timestamp(msg, sk, skb) ((void)0)
#define unix_skb_to_scm(skb, scm) ((void)0)
#define unix_detach_fds(scm, skb) ((void)0)
#define unix_peek_fds(scm, skb) ((void)0)
#define sk_peek_offset_bwd(sk, val) ((void)0)
#define sk_peek_offset_fwd(sk, val) ((void)0)
#define scm_recv_unix(sock, msg, scm, flags) ((void)0)

static int skb_copy_datagram_msg(const struct sk_buff *from, int offset, struct msghdr *msg,
				 int size)
{
	memcpy(msg->buf, from->data + offset, size);
	return 0;
}

static void skb_free_datagram(struct sock *sk, struct sk_buff *skb)
{
	if (--skb->users.refs == 0)
		free(skb);
}

/* The peer's next action, run when the reader next releases its iolock or sleeps. */
enum peer_action { PEER_IDLE, PEER_SEND, PEER_SEND_AND_CLOSE, PEER_CLOSE };

static struct {
	struct unix_sock *receiver;
	enum peer_action at_release;
	enum peer_action at_sleep;
	const char *message;
	int sleeps;
} peer;

/* unix_dgram_sendmsg(): queue under the receiver's state lock, refused once it is shut down. */
static void peer_send(const char *text)
{
	struct sock *other = &peer.receiver->sk;
	struct sk_buff *skb = calloc(1, sizeof(*skb));

	skb->len = strlen(text);
	memcpy(skb->data, text, skb->len);
	skb->users.refs = 1;
	unix_state_lock(other);
	if (other->sk_shutdown & RCV_SHUTDOWN) {
		fprintf(stderr, "the peer sent after the receiver was shut down\n");
		abort();
	}
	skb_queue_tail(&other->sk_receive_queue, skb);
	unix_state_unlock(other);
}

/* unix_release_sock(): the receiver gets SHUTDOWN_MASK under its state lock. */
static void peer_close(void)
{
	struct sock *skpair = &peer.receiver->sk;

	unix_state_lock(skpair);
	WRITE_ONCE(skpair->sk_shutdown, SHUTDOWN_MASK);
	unix_state_unlock(skpair);
}

static void peer_act(enum peer_action *action)
{
	enum peer_action now = *action;

	*action = PEER_IDLE;
	if (now == PEER_SEND || now == PEER_SEND_AND_CLOSE)
		peer_send(peer.message);
	if (now == PEER_SEND_AND_CLOSE || now == PEER_CLOSE)
		peer_close();
}

static void mutex_lock(struct mutex *m)
{
	if (m->held) {
		fprintf(stderr, "iolock taken while held\n");
		abort();
	}
	m->held = 1;
}

static void mutex_unlock(struct mutex *m)
{
	m->held = 0;
	peer_act(&peer.at_release);
}

static long schedule_timeout(long timeo)
{
	if (++peer.sleeps > 8) {
		fprintf(stderr, "a blocking read slept 8 times with nothing to wake it\n");
		abort();
	}
	peer_act(&peer.at_sleep);
	return timeo;
}

#include "net/core/datagram.c"
#include "net/unix/af_unix.c"

static void setup(struct unix_sock *u)
{
	memset(u, 0, sizeof(*u));
	u->sk.sk_type = SOCK_SEQPACKET;
	u->sk.sk_state = TCP_ESTABLISHED;
	u->sk.sk_peek_off = -1;
	u->sk.sk_rcvtimeo = 1000;
	u->sk.sk_receive_queue.next = (struct sk_buff *)&u->sk.sk_receive_queue;
	u->sk.sk_receive_queue.prev = (struct sk_buff *)&u->sk.sk_receive_queue;
	memset(&peer, 0, sizeof(peer));
	peer.receiver = u;
}

/* One read; *got holds what it returned, or nothing. */
static int read_one(struct unix_sock *u, int flags, char *got)
{
	char buf[128] = { 0 };
	struct msghdr msg = { .buf = buf };
	int n = __unix_dgram_recvmsg(&u->sk, &msg, sizeof(buf) - 1, flags);

	if (u->iolock.held || u->lock.held || u->sk.sk_receive_queue.lock.held) {
		fprintf(stderr, "a read returned with a lock held\n");
		abort();
	}
	strcpy(got, n > 0 ? buf : "");
	return n;
}

static void drain(struct unix_sock *u)
{
	struct sk_buff *skb;

	while ((skb = u->sk.sk_receive_queue.next) != (struct sk_buff *)&u->sk.sk_receive_queue) {
		__skb_unlink(skb, &u->sk.sk_receive_queue);
		free(skb);
	}
}

struct expect {
	int n;
	const char *data;
};

static int check(const char *row, int step, int n, const char *got, struct expect want)
{
	if (n == want.n && strcmp(got, want.data) == 0)
		return 0;
	fprintf(stderr, "%s: read %d returned %d \"%s\", expected %d \"%s\"\n", row, step, n, got,
		want.n, want.data);
	return 1;
}

#define OUTPUT "Active Internet connections"

static int run_rows(void)
{
	struct unix_sock u;
	char got[128];
	int bad = 0, n;

	/* The race: the peer sends its output and closes between the reader's two looks. */
	setup(&u);
	peer.message = OUTPUT;
	peer.at_release = PEER_SEND_AND_CLOSE;
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("message-queued-between-the-looks", 1, n, got, (struct expect){ 27, OUTPUT });
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("message-queued-between-the-looks", 2, n, got, (struct expect){ 0, "" });
	drain(&u);

	/* The same with one message read before: the last message must not be lost either. */
	setup(&u);
	peer.message = "first";
	peer_send("first");
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("last-message-queued-between-the-looks", 1, n, got, (struct expect){ 5, "first" });
	peer.message = OUTPUT;
	peer.at_release = PEER_SEND_AND_CLOSE;
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("last-message-queued-between-the-looks", 2, n, got, (struct expect){ 27, OUTPUT });
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("last-message-queued-between-the-looks", 3, n, got, (struct expect){ 0, "" });
	drain(&u);

	/* A peek in the race sees the message and leaves it for the read. */
	setup(&u);
	peer.message = OUTPUT;
	peer.at_release = PEER_SEND_AND_CLOSE;
	n = read_one(&u, MSG_DONTWAIT | MSG_PEEK, got);
	bad |= check("peek-between-the-looks", 1, n, got, (struct expect){ 27, OUTPUT });
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("peek-between-the-looks", 2, n, got, (struct expect){ 27, OUTPUT });
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("peek-between-the-looks", 3, n, got, (struct expect){ 0, "" });
	drain(&u);

	/* The peer closed with nothing queued: the end, at once. */
	setup(&u);
	peer_close();
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("closed-and-empty", 1, n, got, (struct expect){ 0, "" });

	/* The peer closes, sending nothing, between the looks: the end. */
	setup(&u);
	peer.at_release = PEER_CLOSE;
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("closed-between-the-looks", 1, n, got, (struct expect){ 0, "" });

	/* A message queued before the close is read, then the end. */
	setup(&u);
	peer.message = OUTPUT;
	peer_send(OUTPUT);
	peer_close();
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("queued-then-closed", 1, n, got, (struct expect){ 27, OUTPUT });
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("queued-then-closed", 2, n, got, (struct expect){ 0, "" });

	/* Open and empty: no end, try again. */
	setup(&u);
	n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("open-and-empty", 1, n, got, (struct expect){ -EAGAIN, "" });

	/* A message arrives between the looks of an open socket: the read gets it. */
	setup(&u);
	peer.message = OUTPUT;
	peer.at_release = PEER_SEND;
	n = read_one(&u, MSG_DONTWAIT, got);
	if (n == -EAGAIN) /* the first look found the queue empty: the next read gets it */
		n = read_one(&u, MSG_DONTWAIT, got);
	bad |= check("open-message-between-the-looks", 1, n, got, (struct expect){ 27, OUTPUT });
	drain(&u);

	/* A blocking read that sleeps while the peer sends and closes gets the message. */
	setup(&u);
	peer.message = OUTPUT;
	peer.at_sleep = PEER_SEND_AND_CLOSE;
	n = read_one(&u, 0, got);
	bad |= check("blocking-send-and-close-while-asleep", 1, n, got, (struct expect){ 27, OUTPUT });
	n = read_one(&u, 0, got);
	bad |= check("blocking-send-and-close-while-asleep", 2, n, got, (struct expect){ 0, "" });
	drain(&u);

	/* A blocking read that sleeps while the peer closes ends. */
	setup(&u);
	peer.at_sleep = PEER_CLOSE;
	n = read_one(&u, 0, got);
	bad |= check("blocking-close-while-asleep", 1, n, got, (struct expect){ 0, "" });

	return bad;
}

int main(int argc, char **argv)
{
	if (argc != 2 || strcmp(argv[1], "matrix") != 0) {
		fprintf(stderr, "usage: %s matrix\n", argv[0]);
		return 2;
	}
	if (run_rows())
		return 1;
	printf("every row read what the peer sent, then the end\n");
	return 0;
}
