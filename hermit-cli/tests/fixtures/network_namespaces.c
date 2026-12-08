/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// What a guest sees of the network namespaces it makes.
//
// Usage: network_namespaces two|threads|scm|clone|linkadd [dummy|veth|batch]|tundev [tun|tap]
//
// Prints a report whose identities are mapped to labels in first-seen order
// (namespace links and cookies run-wide; ports, abstract names and netlink
// port IDs per namespace, the scope Linux keys them by), so a native run (as
// root of a fresh user and network namespace, `unshare -Urn`) and a Hermit run
// print the same text. Nothing printed depends on the host's interfaces or
// loaded modules: a new network namespace's fallback devices, if the kernel
// makes any, are counted only by whether they are up.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/if_tun.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <netinet/in.h>
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stddef.h>
#ifndef IFF_LOWER_UP
#define IFF_LOWER_UP 0x10000
#endif

#ifndef SO_NETNS_COOKIE
#define SO_NETNS_COOKIE 71
#endif

#define MAXL 64
struct labels {
  char keys[MAXL][128];
  int n;
};

static int label_of(struct labels *l, const char *key) {
  for (int i = 0; i < l->n; i++)
    if (strcmp(l->keys[i], key) == 0) return i + 1;
  snprintf(l->keys[l->n], sizeof l->keys[0], "%s", key);
  return ++l->n;
}

static struct labels ns_links, cookies;
// Per namespace: [0] the namespace the probe starts in, [1] the one it makes.
static struct labels ports[2], unames[2], nlpids[2];

static void die(const char *what) {
  printf("FAIL %s: %s\n", what, strerror(errno));
  fflush(stdout);
  exit(1);
}

static const char *ns_label(const char *path) {
  static char out[4][32];
  static int which;
  char buf[128];
  ssize_t n = readlink(path, buf, sizeof buf - 1);
  char *o = out[which++ % 4];
  if (n < 0) {
    snprintf(o, 32, "error %d", errno);
    return o;
  }
  buf[n] = 0;
  snprintf(o, 32, "NS%d", label_of(&ns_links, buf));
  return o;
}

static int cookie_label(int fd) {
  unsigned long long cookie = 0;
  socklen_t len = sizeof cookie;
  if (getsockopt(fd, SOL_SOCKET, SO_NETNS_COOKIE, &cookie, &len) != 0)
    return -errno;
  char key[32];
  snprintf(key, sizeof key, "%llu", cookie);
  return label_of(&cookies, key);
}

static int inet_bind(int fd, int port) {
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(port)};
  a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  if (bind(fd, (void *)&a, sizeof a) != 0) return -errno;
  socklen_t len = sizeof a;
  if (getsockname(fd, (void *)&a, &len) != 0) die("getsockname inet");
  return ntohs(a.sin_port);
}

static int inet_socket(void) {
  int fd = socket(AF_INET, SOCK_STREAM, 0);
  if (fd < 0) die("socket inet");
  return fd;
}

// Autobind (addrlen == sizeof(sa_family_t)), or bind to `name` (5 bytes) when
// given. Returns 0 and fills `out` with the name, or -errno.
static int unix_bind(int fd, const char *name, char *out) {
  struct sockaddr_un a = {.sun_family = AF_UNIX};
  socklen_t len = sizeof(sa_family_t);
  if (name) {
    memcpy(a.sun_path + 1, name, 5);
    len = offsetof(struct sockaddr_un, sun_path) + 6;
  }
  if (bind(fd, (void *)&a, len) != 0) return -errno;
  len = sizeof a;
  if (getsockname(fd, (void *)&a, &len) != 0) die("getsockname unix");
  int n = len - offsetof(struct sockaddr_un, sun_path) - 1;
  memcpy(out, a.sun_path + 1, n);
  out[n] = 0;
  return 0;
}

static int nl_socket(void) {
  int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
  if (fd < 0) die("socket netlink");
  return fd;
}

static long nl_bind(int fd, unsigned pid) {
  struct sockaddr_nl a = {.nl_family = AF_NETLINK, .nl_pid = pid};
  if (bind(fd, (void *)&a, sizeof a) != 0) return -errno;
  socklen_t len = sizeof a;
  if (getsockname(fd, (void *)&a, &len) != 0) die("getsockname netlink");
  return a.nl_pid;
}

static void lo_flags(const char *ns, int set_up) {
  int fd = socket(AF_INET, SOCK_DGRAM, 0);
  struct ifreq r = {0};
  strcpy(r.ifr_name, "lo");
  if (ioctl(fd, SIOCGIFFLAGS, &r) != 0) die("SIOCGIFFLAGS");
  if (set_up) {
    if (!(r.ifr_flags & IFF_UP)) {
      r.ifr_flags |= IFF_UP;
      if (ioctl(fd, SIOCSIFFLAGS, &r) != 0) die("SIOCSIFFLAGS");
    }
    if (ioctl(fd, SIOCGIFFLAGS, &r) != 0) die("SIOCGIFFLAGS");
  }
  printf("%s lo %s: up=%d loopback=%d running=%d\n", ns,
         set_up ? "after up" : "as found", !!(r.ifr_flags & IFF_UP),
         !!(r.ifr_flags & IFF_LOOPBACK), !!(r.ifr_flags & IFF_RUNNING));
  close(fd);
}

// One RTM_GETLINK dump through rtnetlink: lo's flags, and how many links are
// up (a new namespace's fallback devices, if any, stay down).
static void link_dump(const char *ns) {
  int fd = nl_socket();
  struct {
    struct nlmsghdr h;
    struct ifinfomsg i;
  } req = {.h = {.nlmsg_len = sizeof req,
                 .nlmsg_type = RTM_GETLINK,
                 .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP,
                 .nlmsg_seq = 1},
           .i = {.ifi_family = AF_UNSPEC}};
  if (send(fd, &req, sizeof req, 0) < 0) die("send RTM_GETLINK");
  static char buf[65536];
  int done = 0, up = 0, lo = 0;
  while (!done) {
    ssize_t n = recv(fd, buf, sizeof buf, 0);
    if (n < 0) die("recv RTM_GETLINK");
    for (struct nlmsghdr *h = (void *)buf; NLMSG_OK(h, n); h = NLMSG_NEXT(h, n)) {
      if (h->nlmsg_type == NLMSG_DONE) {
        done = 1;
        break;
      }
      if (h->nlmsg_type != RTM_NEWLINK) continue;
      struct ifinfomsg *i = NLMSG_DATA(h);
      const char *name = "?";
      int len = IFLA_PAYLOAD(h);
      for (struct rtattr *a = IFLA_RTA(i); RTA_OK(a, len); a = RTA_NEXT(a, len))
        if (a->rta_type == IFLA_IFNAME) name = RTA_DATA(a);
      up += !!(i->ifi_flags & IFF_UP);
      if (strcmp(name, "lo") == 0) {
        lo++;
        printf("%s rtnetlink lo: index=%d up=%d lower_up=%d\n", ns, i->ifi_index,
               !!(i->ifi_flags & IFF_UP), !!(i->ifi_flags & IFF_LOWER_UP));
      }
    }
  }
  printf("%s rtnetlink links up: %d, lo links: %d\n", ns, up, lo);
  close(fd);
}

static void if_names(const char *ns) {
  struct if_nameindex *names = if_nameindex();
  if (!names) die("if_nameindex");
  int lo = 0;
  for (struct if_nameindex *i = names; i->if_index; i++) lo += strcmp(i->if_name, "lo") == 0;
  printf("%s interfaces include lo: %d\n", ns, lo);
  if_freenameindex(names);
}

static int proc_rows(const char *path) {
  FILE *f = fopen(path, "r");
  if (!f) return -errno;
  int rows = 0, c, last = '\n';
  while ((c = fgetc(f)) != EOF) {
    if (c == '\n') rows++;
    last = c;
  }
  if (last != '\n') rows++;
  fclose(f);
  return rows - 1;  // without the header
}

// Values the guest chooses itself: a port, an abstract name (not of the five
// hex digits autobind uses) and a netlink port ID.
#define FIXED_PORT 40001
#define FIXED_NAME "x2-ns"
#define FIXED_NLPID 777777

struct ns_set {
  int inet[2];
  char uname[8];
  long nlpid;
  int fds[4];
};

// The sockets of one namespace: two port-0 binds, an autobind, a netlink
// socket with nl_pid 0. `k` selects the per-namespace label scope.
static void make_set(const char *ns, int k, struct ns_set *set) {
  for (int i = 0; i < 2; i++) {
    set->fds[i] = inet_socket();
    set->inet[i] = inet_bind(set->fds[i], 0);
    if (set->inet[i] < 0) {
      errno = -set->inet[i];
      die("bind inet 0");
    }
    char key[16];
    snprintf(key, sizeof key, "%d", set->inet[i]);
    printf("%s inet port-0 bind %d: P%d\n", ns, i + 1, label_of(&ports[k], key));
  }
  set->fds[2] = socket(AF_UNIX, SOCK_STREAM, 0);
  int r = unix_bind(set->fds[2], NULL, set->uname);
  if (r < 0) {
    errno = -r;
    die("autobind");
  }
  printf("%s unix autobind: U%d (5 hex digits: %d)\n", ns,
         label_of(&unames[k], set->uname),
         strlen(set->uname) == 5 && strspn(set->uname, "0123456789abcdef") == 5);
  set->fds[3] = nl_socket();
  set->nlpid = nl_bind(set->fds[3], 0);
  if (set->nlpid < 0) {
    errno = -set->nlpid;
    die("bind netlink");
  }
  char key[24];
  snprintf(key, sizeof key, "%ld", set->nlpid);
  printf("%s netlink nl_pid 0 bind: N%d (nonzero: %d)\n", ns,
         label_of(&nlpids[k], key), set->nlpid != 0);
  for (int i = 0; i < 4; i++)
    printf("%s socket %d cookie: C%d\n", ns, i + 1, cookie_label(set->fds[i]));
}

static const char *outcome(int r) {
  static char out[4][32];
  static int which;
  char *o = out[which++ % 4];
  if (r >= 0)
    snprintf(o, 32, "ok");
  else if (r == -EADDRINUSE)
    snprintf(o, 32, "EADDRINUSE");
  else if (r == -EPERM)
    snprintf(o, 32, "EPERM");
  else if (r == -EINVAL)
    snprintf(o, 32, "EINVAL");
  else
    snprintf(o, 32, "errno %d", -r);
  return o;
}

static int two(void) {
  printf("A ns/net: self=%s thread-self=%s\n", ns_label("/proc/self/ns/net"),
         ns_label("/proc/thread-self/ns/net"));
  lo_flags("A", 1);
  struct ns_set a;
  make_set("A", 0, &a);
  char name[8];
  printf("A explicit bind of the fixed port: %s\n",
         outcome(inet_bind(inet_socket(), FIXED_PORT)));
  printf("A explicit bind of the fixed abstract name: %s\n",
         outcome(unix_bind(socket(AF_UNIX, SOCK_STREAM, 0), FIXED_NAME, name)));
  printf("A explicit bind of the fixed nl_pid: %s\n",
         outcome(nl_bind(nl_socket(), FIXED_NLPID)));
  // Made in A, bound only after the move to B.
  int late_inet = inet_socket(), late_inet2 = inet_socket(), late_inet3 = inet_socket();
  int late_unix = socket(AF_UNIX, SOCK_DGRAM, 0), late_unix2 = socket(AF_UNIX, SOCK_DGRAM, 0);
  int late_nl = nl_socket(), late_nl2 = nl_socket();

  if (unshare(CLONE_NEWNET) != 0) die("unshare(CLONE_NEWNET)");
  printf("B ns/net: self=%s thread-self=%s\n", ns_label("/proc/self/ns/net"),
         ns_label("/proc/thread-self/ns/net"));
  if_names("B");
  lo_flags("B", 0);
  link_dump("B");
  lo_flags("B", 1);
  link_dump("B");
  struct ns_set b;
  make_set("B", 1, &b);

  // Ports, abstract names and netlink port IDs are per namespace: a value A
  // holds is free in B, B's own are not. The values are the guest's own
  // (fixed), so the outcomes are Linux's whatever the kernel or Detcore
  // chose for the port-0 binds above.
  int s = inet_socket();
  printf("B explicit bind of A's fixed port: %s\n", outcome(inet_bind(s, FIXED_PORT)));
  s = inet_socket();
  printf("B second explicit bind of that port: %s\n", outcome(inet_bind(s, FIXED_PORT)));
  s = inet_socket();
  printf("B explicit bind of B's port P1: %s\n", outcome(inet_bind(s, b.inet[0])));
  s = socket(AF_UNIX, SOCK_STREAM, 0);
  printf("B explicit bind of A's fixed abstract name: %s\n",
         outcome(unix_bind(s, FIXED_NAME, name)));
  s = socket(AF_UNIX, SOCK_STREAM, 0);
  printf("B second explicit bind of that name: %s\n",
         outcome(unix_bind(s, FIXED_NAME, name)));
  s = socket(AF_UNIX, SOCK_STREAM, 0);
  printf("B explicit bind of B's autobound name: %s\n",
         outcome(unix_bind(s, b.uname, name)));
  s = nl_socket();
  printf("B explicit bind of A's fixed nl_pid: %s\n", outcome(nl_bind(s, FIXED_NLPID)));
  s = nl_socket();
  printf("B second explicit bind of that nl_pid: %s\n", outcome(nl_bind(s, FIXED_NLPID)));
  s = nl_socket();
  printf("B explicit bind of B's nl_pid: %s\n", outcome(nl_bind(s, b.nlpid)));

  // Sockets made in A keep A: their cookie, and the space their binds use.
  for (int i = 0; i < 4; i++)
    printf("A socket %d cookie after the move: C%d\n", i + 1, cookie_label(a.fds[i]));
  printf("A late socket cookie: C%d\n", cookie_label(late_inet));
  int late_port = inet_bind(late_inet, 0);
  char key[24];
  snprintf(key, sizeof key, "%d", late_port);
  int late_label = label_of(&ports[0], key);
  printf("A late inet port-0 bind: P%d (new in A: %d)\n", late_label, late_label == 3);
  printf("A late explicit bind of A's port P1: %s\n",
         outcome(inet_bind(late_inet2, a.inet[0])));
  printf("A late explicit bind of the fixed port: %s\n",
         outcome(inet_bind(late_inet3, FIXED_PORT)));
  int r = unix_bind(late_unix, NULL, name);
  int late_unix_label = label_of(&unames[0], name);
  printf("A late unix autobind: %s U%d (new in A: %d)\n", outcome(r), late_unix_label,
         late_unix_label == 2);
  printf("A late explicit bind of the fixed abstract name: %s\n",
         outcome(unix_bind(late_unix2, FIXED_NAME, name)));
  long late_pid = nl_bind(late_nl, 0);
  snprintf(key, sizeof key, "%ld", late_pid);
  int late_nl_label = label_of(&nlpids[0], key);
  printf("A late netlink nl_pid 0 bind: N%d (new in A: %d)\n", late_nl_label,
         late_nl_label == 2);
  printf("A late explicit bind of the fixed nl_pid: %s\n",
         outcome(nl_bind(late_nl2, FIXED_NLPID)));
  printf("B /proc/self/net/unix rows: %d\n", proc_rows("/proc/self/net/unix"));
  return 0;
}

static void send_fd(int via, int fd) {
  char byte = 'x';
  struct iovec iov = {.iov_base = &byte, .iov_len = 1};
  union {
    struct cmsghdr h;
    char buf[CMSG_SPACE(sizeof(int))];
  } control = {0};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control.buf,
                     .msg_controllen = sizeof control.buf};
  struct cmsghdr *c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(c), &fd, sizeof fd);
  if (sendmsg(via, &m, 0) != 1) die("sendmsg SCM_RIGHTS");
}

static int recv_fd(int via) {
  char byte;
  struct iovec iov = {.iov_base = &byte, .iov_len = 1};
  union {
    struct cmsghdr h;
    char buf[CMSG_SPACE(sizeof(int))];
  } control = {0};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control.buf,
                     .msg_controllen = sizeof control.buf};
  if (recvmsg(via, &m, 0) != 1) die("recvmsg SCM_RIGHTS");
  struct cmsghdr *c = CMSG_FIRSTHDR(&m);
  if (!c || c->cmsg_type != SCM_RIGHTS) die("no SCM_RIGHTS");
  int fd;
  memcpy(&fd, CMSG_DATA(c), sizeof fd);
  return fd;
}

// Sockets passed by SCM_RIGHTS between a process in A and one in B keep the
// namespace they were made in.
static int scm(void) {
  int pair[2];
  if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair)) die("socketpair");
  lo_flags("A", 1);
  int a_sock = inet_socket();
  printf("A socket cookie: C%d\n", cookie_label(a_sock));
  printf("A explicit bind of the fixed port: %s\n",
         outcome(inet_bind(inet_socket(), FIXED_PORT)));
  fflush(stdout);
  pid_t child = fork();
  if (child < 0) die("fork");
  if (child == 0) {
    close(pair[0]);
    if (unshare(CLONE_NEWNET) != 0) die("unshare(CLONE_NEWNET)");
    lo_flags("B", 1);
    int b_sock = inet_socket();
    printf("B socket cookie: C%d\n", cookie_label(b_sock));
    fflush(stdout);
    send_fd(pair[1], b_sock);
    int got = recv_fd(pair[1]);
    printf("B received A's socket, cookie: C%d\n", cookie_label(got));
    printf("B explicit bind of received A socket to the fixed port: %s\n",
           outcome(inet_bind(got, FIXED_PORT)));
    int b2 = inet_socket();
    printf("B explicit bind of a B socket to the fixed port: %s\n",
           outcome(inet_bind(b2, FIXED_PORT)));
    fflush(stdout);
    _exit(0);
  }
  close(pair[1]);
  int got = recv_fd(pair[0]);
  printf("A received B's socket, cookie: C%d\n", cookie_label(got));
  int port = inet_bind(got, 0);
  printf("A port-0 bind of received B socket: %s\n", outcome(port));
  send_fd(pair[0], a_sock);
  int status;
  waitpid(child, &status, 0);
  printf("B exited: %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  printf("A received B socket cookie after B exited: C%d\n", cookie_label(got));
  return 0;
}

// clone(CLONE_NEWUSER | CLONE_NEWNET): the child sees only lo, down.
static int clone_child(void *unused) {
  (void)unused;
  printf("child ns/net: %s\n", ns_label("/proc/self/ns/net"));
  if_names("child");
  lo_flags("child", 0);
  link_dump("child");
  int fd = inet_socket();
  printf("child socket cookie: C%d\n", cookie_label(fd));
  fflush(stdout);
  return 0;
}

static char clone_stack[1 << 20];

static int clone_mode(void) {
  printf("parent ns/net: %s\n", ns_label("/proc/self/ns/net"));
  int fd = inet_socket();
  printf("parent socket cookie: C%d\n", cookie_label(fd));
  fflush(stdout);
  pid_t child = clone(clone_child, clone_stack + sizeof clone_stack,
                      CLONE_NEWUSER | CLONE_NEWNET | SIGCHLD, NULL);
  if (child < 0) die("clone(CLONE_NEWUSER|CLONE_NEWNET)");
  int status;
  waitpid(child, &status, 0);
  printf("child exited: %d\n", WIFEXITED(status) ? WEXITSTATUS(status) : -1);
  printf("parent socket cookie after: C%d\n", cookie_label(fd));
  return 0;
}

// One rtnetlink attribute appended to the message `h` (of capacity `cap`).
static struct rtattr *add_attr(struct nlmsghdr *h, size_t cap, int type, const void *data,
                               size_t len) {
  struct rtattr *a = (struct rtattr *)((char *)h + NLMSG_ALIGN(h->nlmsg_len));
  if (NLMSG_ALIGN(h->nlmsg_len) + RTA_SPACE(len) > cap) die("netlink message too long");
  a->rta_type = type;
  a->rta_len = RTA_LENGTH(len);
  if (len) {
    if (data)
      memcpy(RTA_DATA(a), data, len);
    else
      memset(RTA_DATA(a), 0, len);
  }
  h->nlmsg_len = NLMSG_ALIGN(h->nlmsg_len) + RTA_SPACE(len);
  return a;
}

static void end_nest(struct nlmsghdr *h, struct rtattr *nest) {
  nest->rta_len = (char *)h + h->nlmsg_len - (char *)nest;
}

struct link_request {
  struct nlmsghdr h;
  struct ifinfomsg i;
  char attrs[512];
};

static void build_link_add(struct link_request *req, const char *name, const char *kind,
                           const char *peer);

// `ip link add NAME type KIND [peer name PEER]` as one RTM_NEWLINK request:
// 0 when the kernel created the link, or -errno from the send or the ack.
// With `batched`, the request is the second datagram of a sendmmsg batch whose
// first is a link dump request.
static int link_add_send(const char *name, const char *kind, const char *peer, int batched) {
  int fd = nl_socket();
  struct link_request req;
  build_link_add(&req, name, kind, peer);
  if (batched) {
    struct {
      struct nlmsghdr h;
      struct ifinfomsg i;
    } dump = {.h = {.nlmsg_len = sizeof dump,
                    .nlmsg_type = RTM_GETLINK,
                    .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP,
                    .nlmsg_seq = 2},
              .i = {.ifi_family = AF_UNSPEC}};
    struct iovec iov[2] = {{&dump, sizeof dump}, {&req, req.h.nlmsg_len}};
    struct mmsghdr msgs[2];
    memset(msgs, 0, sizeof msgs);
    msgs[0].msg_hdr.msg_iov = &iov[0];
    msgs[0].msg_hdr.msg_iovlen = 1;
    msgs[1].msg_hdr.msg_iov = &iov[1];
    msgs[1].msg_hdr.msg_iovlen = 1;
    int sent = sendmmsg(fd, msgs, 2, 0);
    int e = errno;
    close(fd);
    if (sent < 0) return -e;
    return sent == 2 ? 0 : -EIO;
  }
  if (send(fd, &req, req.h.nlmsg_len, 0) < 0) {
    int e = errno;
    close(fd);
    return -e;
  }
  char buf[4096];
  ssize_t n = recv(fd, buf, sizeof buf, 0);
  close(fd);
  if (n < 0) return -errno;
  struct nlmsghdr *h = (struct nlmsghdr *)buf;
  if (!NLMSG_OK(h, n) || h->nlmsg_type != NLMSG_ERROR) return -EPROTO;
  return ((struct nlmsgerr *)NLMSG_DATA(h))->error;
}

static void build_link_add(struct link_request *req_out, const char *name, const char *kind,
                           const char *peer) {
  struct link_request req;
  memset(&req, 0, sizeof req);
  req.h.nlmsg_len = NLMSG_LENGTH(sizeof(struct ifinfomsg));
  req.h.nlmsg_type = RTM_NEWLINK;
  req.h.nlmsg_flags = NLM_F_REQUEST | NLM_F_CREATE | NLM_F_EXCL | NLM_F_ACK;
  req.h.nlmsg_seq = 1;
  req.i.ifi_family = AF_UNSPEC;
  add_attr(&req.h, sizeof req, IFLA_IFNAME, name, strlen(name) + 1);
  struct rtattr *info = add_attr(&req.h, sizeof req, IFLA_LINKINFO, NULL, 0);
  add_attr(&req.h, sizeof req, IFLA_INFO_KIND, kind, strlen(kind));
  if (peer) {
    struct rtattr *data = add_attr(&req.h, sizeof req, IFLA_INFO_DATA, NULL, 0);
    struct rtattr *peer_info = add_attr(&req.h, sizeof req, 1 /* VETH_INFO_PEER */, NULL,
                                        sizeof(struct ifinfomsg));
    add_attr(&req.h, sizeof req, IFLA_IFNAME, peer, strlen(peer) + 1);
    end_nest(&req.h, peer_info);
    end_nest(&req.h, data);
  }
  end_nest(&req.h, info);
  *req_out = req;
}

// Creating a dummy link, or a veth pair, in a network namespace the guest made;
// `batch` sends the dummy's request behind a dump request in one sendmmsg.
static int linkadd(const char *kind) {
  if (unshare(CLONE_NEWNET) != 0) die("unshare(CLONE_NEWNET)");
  int r = strcmp(kind, "veth") == 0    ? link_add_send("v0", "veth", "v1", 0)
          : strcmp(kind, "batch") == 0 ? link_add_send("d0", "dummy", NULL, 1)
                                       : link_add_send("d0", kind, NULL, 0);
  printf("linkadd %s: %s\n", kind, r == -EOPNOTSUPP ? "EOPNOTSUPP" : outcome(r));
  return 0;
}

// A TUN or TAP device made in a network namespace the guest made: the outcome
// of TUNSETIFF on /dev/net/tun.
static int tundev(const char *kind) {
  if (unshare(CLONE_NEWNET) != 0) die("unshare(CLONE_NEWNET)");
  int fd = open("/dev/net/tun", O_RDWR);
  if (fd < 0) die("open /dev/net/tun");
  struct ifreq r;
  memset(&r, 0, sizeof r);
  int tap = strcmp(kind, "tap") == 0;
  strcpy(r.ifr_name, tap ? "tap0" : "tun0");
  r.ifr_flags = (tap ? IFF_TAP : IFF_TUN) | IFF_NO_PI;
  int ret = ioctl(fd, TUNSETIFF, &r) == 0 ? 0 : -errno;
  printf("tundev %s: %s\n", kind, ret == -EOPNOTSUPP ? "EOPNOTSUPP" : outcome(ret));
  return 0;
}

static int pipe_go[2], pipe_done[2];

static void *sibling(void *unused) {
  (void)unused;
  char c;
  if (read(pipe_go[0], &c, 1) != 1) die("read go");
  if (unshare(CLONE_NEWNET) != 0) die("thread unshare(CLONE_NEWNET)");
  printf("T ns/net: self=%s thread-self=%s\n", ns_label("/proc/self/ns/net"),
         ns_label("/proc/thread-self/ns/net"));
  lo_flags("T", 0);
  int fd = inet_socket();
  int port = inet_bind(fd, 0);
  printf("T inet port-0 bind: %s cookie C%d\n", outcome(port), cookie_label(fd));
  int u = socket(AF_UNIX, SOCK_STREAM, 0);
  char name[8];
  printf("T unix autobind: %s cookie C%d\n", outcome(unix_bind(u, NULL, name)),
         cookie_label(u));
  printf("T /proc/thread-self/net/unix rows: %d\n",
         proc_rows("/proc/thread-self/net/unix"));
  printf("T /proc/self/net/dev rows: %d, /proc/thread-self/net/dev rows: %d\n",
         proc_rows("/proc/self/net/dev"), proc_rows("/proc/thread-self/net/dev"));
  fflush(stdout);
  if (write(pipe_done[1], "x", 1) != 1) die("write done");
  return NULL;
}

static int threads(void) {
  if (pipe(pipe_go) || pipe(pipe_done)) die("pipe");
  printf("L ns/net: self=%s thread-self=%s\n", ns_label("/proc/self/ns/net"),
         ns_label("/proc/thread-self/ns/net"));
  lo_flags("L", 1);
  pthread_t t;
  if (pthread_create(&t, NULL, sibling, NULL)) die("pthread_create");
  fflush(stdout);
  if (write(pipe_go[1], "x", 1) != 1) die("write go");
  char c;
  if (read(pipe_done[0], &c, 1) != 1) die("read done");
  pthread_join(t, NULL);
  printf("L ns/net after: self=%s thread-self=%s\n", ns_label("/proc/self/ns/net"),
         ns_label("/proc/thread-self/ns/net"));
  int fd = inet_socket();
  printf("L inet port-0 bind: %s cookie C%d\n", outcome(inet_bind(fd, 0)),
         cookie_label(fd));
  printf("L /proc/self/net/dev rows: %d\n", proc_rows("/proc/self/net/dev"));
  return 0;
}

int main(int argc, char **argv) {
  setvbuf(stdout, NULL, _IOLBF, 0);
  const char *mode = argc > 1 ? argv[1] : "two";
  int r = strcmp(mode, "threads") == 0 ? threads()
          : strcmp(mode, "scm") == 0   ? scm()
          : strcmp(mode, "clone") == 0 ? clone_mode()
          : strcmp(mode, "linkadd") == 0 ? linkadd(argc > 2 ? argv[2] : "dummy")
          : strcmp(mode, "tundev") == 0  ? tundev(argc > 2 ? argv[2] : "tun")
                                       : two();
  printf("labels: namespaces=%d cookies=%d\n", ns_links.n, cookies.n);
  return r;
}
