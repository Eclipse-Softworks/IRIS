/* Extended IRIS runtime helpers staged alongside iris_runtime.h and included
 * by iris_runtime.c. Keeping extensions modular avoids bloating iris_runtime.c. */

#ifndef IRIS_EXT_RUNTIME_H
#define IRIS_EXT_RUNTIME_H

#include "iris_crypto_ed25519.h"

#ifndef __IRIS_WASM_STUB
#ifndef _WIN32
#include <dlfcn.h>
#include <fcntl.h>
#include <signal.h>
#endif
#endif

#if IRIS_ERROR_TRAPS && !defined(__IRIS_WASM_STUB)
static IRIS_THREAD_LOCAL int iris_hw_trap_active = 0;

#ifdef _WIN32
static volatile LONG iris_veh_installed = 0;

static LONG CALLBACK iris_veh_trap_handler(PEXCEPTION_POINTERS ep) {
  if (!iris_hw_trap_active || !iris_current_trap || !ep || !ep->ExceptionRecord) {
    return EXCEPTION_CONTINUE_SEARCH;
  }
  DWORD code = ep->ExceptionRecord->ExceptionCode;
  const char *msg = NULL;
  if (code == EXCEPTION_INT_DIVIDE_BY_ZERO) {
    msg = "hardware trap: integer division by zero";
  } else if (code == EXCEPTION_ACCESS_VIOLATION) {
    msg = "hardware trap: invalid memory access";
  } else if (code == EXCEPTION_ILLEGAL_INSTRUCTION) {
    msg = "hardware trap: illegal instruction";
  } else if (code == EXCEPTION_STACK_OVERFLOW) {
    msg = "hardware trap: stack overflow";
  } else {
    return EXCEPTION_CONTINUE_SEARCH;
  }
  iris_hw_trap_active = 0;
  IrisErrorTrap *trap = iris_current_trap;
  iris_current_trap = trap->prev;
  snprintf(trap->message, sizeof(trap->message), "%s", msg);
  longjmp(trap->jump, 1);
  return EXCEPTION_CONTINUE_SEARCH;
}

static void iris_ensure_veh_installed(void) {
  if (InterlockedCompareExchange(&iris_veh_installed, 1, 0) == 0) {
    AddVectoredExceptionHandler(1, iris_veh_trap_handler);
  }
}
#else
static void iris_posix_hw_signal_handler(int sig) {
  if (!iris_hw_trap_active || !iris_current_trap) {
    signal(sig, SIG_DFL);
    raise(sig);
    return;
  }
  const char *msg = "hardware trap: fatal signal";
  if (sig == SIGFPE) msg = "hardware trap: arithmetic/divide-by-zero fault (SIGFPE)";
  else if (sig == SIGSEGV) msg = "hardware trap: segmentation fault (SIGSEGV)";
  else if (sig == SIGBUS) msg = "hardware trap: bus error (SIGBUS)";
  else if (sig == SIGILL) msg = "hardware trap: illegal instruction (SIGILL)";
  iris_hw_trap_active = 0;
  IrisErrorTrap *trap = iris_current_trap;
  iris_current_trap = trap->prev;
  snprintf(trap->message, sizeof(trap->message), "%s", msg);
  longjmp(trap->jump, 1);
}
#endif
#endif

int iris_call_trapped(void (*fn)(void *), void *ctx, char *err_buf,
                      size_t err_cap) {
#if IRIS_ERROR_TRAPS
  IrisErrorTrap trap;
  iris_error_trap_push(&trap);
#if !defined(__IRIS_WASM_STUB)
  int prev_hw = iris_hw_trap_active;
#ifdef _WIN32
  iris_ensure_veh_installed();
#else
  struct sigaction sa_new, old_fpe, old_segv, old_bus, old_ill;
  memset(&sa_new, 0, sizeof(sa_new));
  sa_new.sa_handler = iris_posix_hw_signal_handler;
  sigemptyset(&sa_new.sa_mask);
  sa_new.sa_flags = SA_NODEFER;
  sigaction(SIGFPE, &sa_new, &old_fpe);
  sigaction(SIGSEGV, &sa_new, &old_segv);
  sigaction(SIGBUS, &sa_new, &old_bus);
  sigaction(SIGILL, &sa_new, &old_ill);
#endif
#endif
  if (IRIS_TRAP_SET(&trap) == 0) {
#if !defined(__IRIS_WASM_STUB)
    iris_hw_trap_active = 1;
#endif
    fn(ctx);
#if !defined(__IRIS_WASM_STUB)
    iris_hw_trap_active = prev_hw;
#ifndef _WIN32
    sigaction(SIGFPE, &old_fpe, NULL);
    sigaction(SIGSEGV, &old_segv, NULL);
    sigaction(SIGBUS, &old_bus, NULL);
    sigaction(SIGILL, &old_ill, NULL);
#endif
#endif
    iris_error_trap_pop(&trap);
    return 0;
  }
#if !defined(__IRIS_WASM_STUB)
  iris_hw_trap_active = prev_hw;
#ifndef _WIN32
  sigaction(SIGFPE, &old_fpe, NULL);
  sigaction(SIGSEGV, &old_segv, NULL);
  sigaction(SIGBUS, &old_bus, NULL);
  sigaction(SIGILL, &old_ill, NULL);
#endif
#endif
  iris_error_trap_pop(&trap);
  if (err_buf && err_cap > 0) {
    snprintf(err_buf, err_cap, "%s",
             trap.message[0] ? trap.message : "runtime trap");
  }
  return 1;
#else
  (void)err_buf;
  (void)err_cap;
  fn(ctx);
  return 0;
#endif
}

/* ── Zero-latency async executor socket wakeup pair ───────────────────────── */

#ifdef __IRIS_WASM_STUB
static int64_t iris_async_wakeup_fd(void) { return -1; }
static void iris_async_wakeup_signal(void) {}
static void iris_async_wakeup_drain(void) {}
#else
static pthread_mutex_t iris_wake_fd_mu = PTHREAD_MUTEX_INITIALIZER;
static int iris_wake_fd_init = 0; /* 0 = uninit, 1 = ok, -1 = failed */
static int64_t iris_wake_rd = -1;
static int64_t iris_wake_wr = -1;

static int64_t iris_async_wakeup_fd(void) {
  if (iris_wake_fd_init == 1) return iris_wake_rd;
  if (iris_wake_fd_init == -1) return -1;
  pthread_mutex_lock(&iris_wake_fd_mu);
  if (iris_wake_fd_init == 0) {
#ifdef _WIN32
    typedef int(WSAAPI * fn_getsockname_t)(SOCKET, struct sockaddr *, int *);
    typedef int(WSAAPI * fn_ioctlsocket_t)(SOCKET, long, u_long *);
    ensure_wsa();
    if (iris_load_ws2()) {
      HMODULE mod = GetModuleHandleA("ws2_32.dll");
      fn_getsockname_t p_gsn =
          mod ? (fn_getsockname_t)(void *)GetProcAddress(mod, "getsockname") : NULL;
      fn_ioctlsocket_t p_ioctl =
          mod ? (fn_ioctlsocket_t)(void *)GetProcAddress(mod, "ioctlsocket") : NULL;
      if (p_gsn && p_ioctl) {
        SOCKET ln = p_socket(AF_INET, SOCK_STREAM, 0);
        if (ln != INVALID_SOCKET) {
          struct sockaddr_in addr;
          memset(&addr, 0, sizeof(addr));
          addr.sin_family = AF_INET;
          p_inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr);
          addr.sin_port = 0;
          int alen = (int)sizeof(addr);
          if (p_bind(ln, (struct sockaddr *)&addr, alen) == 0 &&
              p_listen(ln, 1) == 0 &&
              p_gsn(ln, (struct sockaddr *)&addr, &alen) == 0) {
            SOCKET wr = p_socket(AF_INET, SOCK_STREAM, 0);
            if (wr != INVALID_SOCKET) {
              if (p_connect(wr, (struct sockaddr *)&addr, alen) == 0) {
                SOCKET rd = p_accept(ln, NULL, NULL);
                if (rd != INVALID_SOCKET) {
                  u_long nb = 1UL;
                  int one = 1;
                  p_ioctl(rd, FIONBIO, &nb);
                  p_ioctl(wr, FIONBIO, &nb);
                  p_setsockopt(wr, 6, 1, (const char *)&one, (int)sizeof(one));
                  p_setsockopt(rd, 6, 1, (const char *)&one, (int)sizeof(one));
                  iris_wake_rd = (int64_t)rd;
                  iris_wake_wr = (int64_t)wr;
                  iris_wake_fd_init = 1;
                } else {
                  p_closesocket(wr);
                }
              } else {
                p_closesocket(wr);
              }
            }
          }
          p_closesocket(ln);
        }
      }
    }
    if (iris_wake_fd_init == 0) iris_wake_fd_init = -1;
#else
    int fds[2];
    if (pipe(fds) == 0) {
      int fl0 = fcntl(fds[0], F_GETFL, 0);
      int fl1 = fcntl(fds[1], F_GETFL, 0);
      if (fl0 >= 0) fcntl(fds[0], F_SETFL, fl0 | O_NONBLOCK);
      if (fl1 >= 0) fcntl(fds[1], F_SETFL, fl1 | O_NONBLOCK);
      iris_wake_rd = (int64_t)fds[0];
      iris_wake_wr = (int64_t)fds[1];
      iris_wake_fd_init = 1;
    } else {
      iris_wake_fd_init = -1;
    }
#endif
  }
  int64_t out = (iris_wake_fd_init == 1) ? iris_wake_rd : -1;
  pthread_mutex_unlock(&iris_wake_fd_mu);
  return out;
}

static void iris_async_wakeup_signal(void) {
  if (iris_wake_fd_init != 1 || iris_wake_wr < 0) return;
  char b = 'w';
#ifdef _WIN32
  if (p_send) (void)p_send((SOCKET)iris_wake_wr, &b, 1, 0);
#else
  ssize_t rc = write((int)iris_wake_wr, &b, 1);
  (void)rc;
#endif
}

static void iris_async_wakeup_drain(void) {
  if (iris_wake_fd_init != 1 || iris_wake_rd < 0) return;
  char buf[64];
#ifdef _WIN32
  if (p_recv) {
    while (p_recv((SOCKET)iris_wake_rd, buf, (int)sizeof(buf), 0) > 0) {}
  }
#else
  while (read((int)iris_wake_rd, buf, sizeof(buf)) > 0) {}
#endif
}
#endif

/* ── Non-blocking async TCP connect/write extensions ──────────────────────── */

#ifndef __IRIS_WASM_STUB

static int iris_set_nonblocking_fd(int64_t fd, int nb) {
#ifdef _WIN32
  typedef int(WSAAPI * fn_ioctlsocket_t)(SOCKET, long, u_long *);
  static fn_ioctlsocket_t p_ioctl = NULL;
  if (!p_ioctl) {
    HMODULE mod = GetModuleHandleA("ws2_32.dll");
    if (!mod) mod = LoadLibraryA("ws2_32.dll");
    if (mod) p_ioctl = (fn_ioctlsocket_t)(void *)GetProcAddress(mod, "ioctlsocket");
  }
  if (!p_ioctl) return -1;
  u_long mode = nb ? 1UL : 0UL;
  return p_ioctl((SOCKET)fd, FIONBIO, &mode) == 0 ? 0 : -1;
#else
  int flags = fcntl((int)fd, F_GETFL, 0);
  if (flags < 0) return -1;
  if (nb) flags |= O_NONBLOCK;
  else flags &= ~O_NONBLOCK;
  return fcntl((int)fd, F_SETFL, flags) == 0 ? 0 : -1;
#endif
}

int64_t iris_tcp_connect_start(const char *host, int64_t port) {
  iris_sandbox_require_conn_open(host);
  if (!host || port <= 0 || port > 65535) return -1;
#ifdef _WIN32
  ensure_wsa();
  if (!iris_load_ws2()) return -1;
  typedef int(WSAAPI * fn_wsa_err_t)(void);
  static fn_wsa_err_t p_wsa_err = NULL;
  if (!p_wsa_err) {
    HMODULE mod = GetModuleHandleA("ws2_32.dll");
    if (mod) p_wsa_err = (fn_wsa_err_t)(void *)GetProcAddress(mod, "WSAGetLastError");
  }
  SOCKET s = p_socket(AF_INET, SOCK_STREAM, 0);
  if (s == INVALID_SOCKET) return -1;
  if (iris_set_nonblocking_fd((int64_t)s, 1) != 0) {
    p_closesocket(s);
    return -1;
  }
  struct addrinfo hints = {0}, *res = NULL;
  hints.ai_family = AF_INET;
  hints.ai_socktype = SOCK_STREAM;
  char port_str[16];
  snprintf(port_str, sizeof(port_str), "%lld", (long long)port);
  if (p_getaddrinfo(host, port_str, &hints, &res) != 0) {
    p_closesocket(s);
    return -1;
  }
  int rc = p_connect(s, res->ai_addr, (int)res->ai_addrlen);
  p_freeaddrinfo(res);
  if (rc != 0) {
    int err = p_wsa_err ? p_wsa_err() : 0;
    if (err != WSAEWOULDBLOCK && err != WSAEINPROGRESS && err != WSAEALREADY) {
      p_closesocket(s);
      return -1;
    }
  }
  iris_sandbox_track_conn_open((int64_t)s);
  return (int64_t)s;
#else
  int s = socket(AF_INET, SOCK_STREAM, 0);
  if (s < 0) return -1;
  iris_no_sigpipe(s);
  if (iris_set_nonblocking_fd((int64_t)s, 1) != 0) {
    close(s);
    return -1;
  }
  struct addrinfo hints = {0}, *res = NULL;
  hints.ai_family = AF_INET;
  hints.ai_socktype = SOCK_STREAM;
  char port_str[16];
  snprintf(port_str, sizeof(port_str), "%lld", (long long)port);
  if (getaddrinfo(host, port_str, &hints, &res) != 0) {
    close(s);
    return -1;
  }
  int rc = connect(s, res->ai_addr, res->ai_addrlen);
  freeaddrinfo(res);
  if (rc != 0 && errno != EINPROGRESS && errno != EWOULDBLOCK && errno != EALREADY) {
    close(s);
    return -1;
  }
  iris_sandbox_track_conn_open((int64_t)s);
  return (int64_t)s;
#endif
}

#ifdef _WIN32
typedef int(WSAAPI *iris_fn_getsockopt_t)(SOCKET, int, int, char *, int *);
static iris_fn_getsockopt_t iris_load_getsockopt(void) {
  HMODULE mod = GetModuleHandleA("ws2_32.dll");
  return mod ? (iris_fn_getsockopt_t)(void *)GetProcAddress(mod, "getsockopt") : NULL;
}
#endif

int64_t iris_tcp_connect_finish(int64_t fd) {
  if (fd < 0) return -1;
#ifdef _WIN32
  iris_fn_getsockopt_t p_getsockopt = iris_load_getsockopt();
  int so_err = 0;
  int len = (int)sizeof(so_err);
  if (p_getsockopt && p_getsockopt((SOCKET)fd, SOL_SOCKET, SO_ERROR, (char *)&so_err, &len) != 0) {
    return -1;
  }
  if (so_err != 0) return -1;
  iris_set_nonblocking_fd(fd, 0);
  return 0;
#else
  int so_err = 0;
  socklen_t len = (socklen_t)sizeof(so_err);
  if (getsockopt((int)fd, SOL_SOCKET, SO_ERROR, &so_err, &len) != 0 || so_err != 0) {
    return -1;
  }
  iris_set_nonblocking_fd(fd, 0);
  return 0;
#endif
}

int64_t iris_tcp_write_nonblocking(int64_t fd, const char *data, int64_t offset) {
  if (fd < 0 || !data || offset < 0) return -1;
  size_t total = strlen(data);
  if ((size_t)offset >= total) return 0;
  size_t rem = total - (size_t)offset;
  if (iris_set_nonblocking_fd(fd, 1) != 0) return -1;
#ifdef _WIN32
  typedef int(WSAAPI * fn_wsa_err_t)(void);
  static fn_wsa_err_t p_wsa_err = NULL;
  if (!p_wsa_err) {
    HMODULE mod = GetModuleHandleA("ws2_32.dll");
    if (mod) p_wsa_err = (fn_wsa_err_t)(void *)GetProcAddress(mod, "WSAGetLastError");
  }
  int chunk = rem > 65536u ? 65536 : (int)rem;
  int n = p_send((SOCKET)fd, data + offset, chunk, 0);
  if (n > 0) {
    iris_set_nonblocking_fd(fd, 0);
    return (int64_t)n;
  }
  int err = p_wsa_err ? p_wsa_err() : 0;
  iris_set_nonblocking_fd(fd, 0);
  if (n < 0 && (err == WSAEWOULDBLOCK || err == WSAEINTR)) return 0;
  return -1;
#else
  ssize_t n = send((int)fd, data + offset, rem, IRIS_SEND_FLAGS);
  int err = errno;
  iris_set_nonblocking_fd(fd, 0);
  if (n > 0) return (int64_t)n;
  if (n < 0 && (err == EAGAIN || err == EWOULDBLOCK || err == EINTR)) return 0;
  return -1;
#endif
}

#else /* __IRIS_WASM_STUB */

int64_t iris_tcp_connect_start(const char *host, int64_t port) { (void)host; (void)port; return -1; }
int64_t iris_tcp_connect_finish(int64_t fd) { (void)fd; return -1; }
int64_t iris_tcp_write_nonblocking(int64_t fd, const char *data, int64_t offset) {
  (void)fd; (void)data; (void)offset; return -1;
}

#endif

/* ── Lazy dynamic loader for iris_net_tls cdylib ──────────────────────────── */

#ifndef __IRIS_WASM_STUB

typedef int64_t (*iris_fn_tls_listen_t)(const char *, int64_t, const char *, const char *, const char *);
typedef int64_t (*iris_fn_tls_listener_port_t)(int64_t);
typedef int64_t (*iris_fn_tls_accept_t)(int64_t);
typedef int64_t (*iris_fn_tls_connect_t)(const char *, int64_t, const char *, const char *, const char *);
typedef int64_t (*iris_fn_tls_read_t)(int64_t, int64_t, char *, int64_t);
typedef int64_t (*iris_fn_tls_write_t)(int64_t, const char *, int64_t);
typedef int64_t (*iris_fn_tls_peer_sha_t)(int64_t, char *, int64_t);
typedef int64_t (*iris_fn_tls_close_t)(int64_t);
typedef int64_t (*iris_fn_tls_set_timeout_t)(int64_t, int64_t, int64_t);

static struct {
  int state;
  iris_fn_tls_listen_t listen;
  iris_fn_tls_listener_port_t listener_port;
  iris_fn_tls_accept_t accept;
  iris_fn_tls_connect_t connect;
  iris_fn_tls_read_t read;
  iris_fn_tls_write_t write;
  iris_fn_tls_peer_sha_t peer_sha;
  iris_fn_tls_close_t close_stream;
  iris_fn_tls_close_t close_listener;
  iris_fn_tls_set_timeout_t set_timeout; /* NULL in a library from before 1.1.0 */
} g_iris_tls = {0};

static void *iris_tls_try_open(const char *path) {
  if (!path || !path[0]) return NULL;
#ifdef _WIN32
  return (void *)LoadLibraryA(path);
#else
  return dlopen(path, RTLD_LAZY);
#endif
}

static void *iris_tls_sym(void *h, const char *name) {
#ifdef _WIN32
  return (void *)GetProcAddress((HMODULE)h, name);
#else
  return dlsym(h, name);
#endif
}

#ifdef __APPLE__
#include <mach-o/dyld.h>
#endif

/* The folder of the running program, or 0 when the system does not say. */
static int iris_program_folder(char *out, size_t size) {
#ifdef _WIN32
  DWORD n = GetModuleFileNameA(NULL, out, (DWORD)size);
  if (n == 0 || n >= size) return 0;
  char *slash = strrchr(out, '\\');
#else
#ifdef __APPLE__
  uint32_t n = (uint32_t)size;
  if (_NSGetExecutablePath(out, &n) != 0) return 0;
#else
  ssize_t n = readlink("/proc/self/exe", out, size - 1);
  if (n <= 0) return 0;
  out[n] = '\0';
#endif
  char *slash = strrchr(out, '/');
#endif
  if (!slash) return 0;
  *slash = '\0';
  return 1;
}

#ifdef _WIN32
#define IRIS_SEP "\\"
#define IRIS_LIBRARY(stem) stem ".dll"
#elif defined(__APPLE__)
#define IRIS_SEP "/"
#define IRIS_LIBRARY(stem) "lib" stem ".dylib"
#else
#define IRIS_SEP "/"
#define IRIS_LIBRARY(stem) "lib" stem ".so"
#endif

/* A library that comes with the compiler: the one that the variable `named`
 * gives, or `file` beside this program, beside the compiler that started it
 * (IRIS_HOST_DIR), in the build folders of the source tree, or where the system
 * looks. "none" or "0" in the variable turns it off. */
static void *iris_open_helper(const char *named, const char *file) {
  static const char *const beside[] = {"", ".." IRIS_SEP "lib" IRIS_SEP,
                                       ".." IRIS_SEP ".." IRIS_SEP,
                                       ".." IRIS_SEP "share" IRIS_SEP "iris" IRIS_SEP,
                                       ".." IRIS_SEP "Frameworks" IRIS_SEP};
#ifdef _WIN32
  static const char *const installed[] = {""};
#else
  static const char *const installed[] = {"/usr/local/lib/", "/usr/share/iris/",
                                          "/usr/local/share/iris/", ""};
#endif
  static const char *const built[] = {"target" IRIS_SEP "debug" IRIS_SEP,
                                      "target" IRIS_SEP "release" IRIS_SEP};
  const char *given = getenv(named);
  if (given && (strcmp(given, "none") == 0 || strcmp(given, "0") == 0)) return NULL;
  void *h = iris_tls_try_open(given);
  char own[4096], path[4096 + 96];
  const char *folders[] = {iris_program_folder(own, sizeof own) ? own : NULL,
                           getenv("IRIS_HOST_DIR")};
  for (int f = 0; f < 2 && !h; f++) {
    if (!folders[f] || !folders[f][0] || strlen(folders[f]) >= 4096) continue;
    for (size_t i = 0; i < sizeof beside / sizeof *beside && !h; i++) {
      snprintf(path, sizeof path, "%s" IRIS_SEP "%s%s", folders[f], beside[i], file);
      h = iris_tls_try_open(path);
    }
  }
  for (int i = 0; i < 2 && !h; i++) {
    snprintf(path, sizeof path, "%s%s", built[i], file);
    h = iris_tls_try_open(path);
  }
  for (size_t i = 0; i < sizeof installed / sizeof *installed && !h; i++) {
    snprintf(path, sizeof path, "%s%s", installed[i], file);
    h = iris_tls_try_open(path);
  }
  return h;
}

static int iris_load_net_tls(void) {
  if (g_iris_tls.state == 1) return 1;
  if (g_iris_tls.state == -1) return 0;

  void *h = iris_open_helper("IRIS_TLS_LIB", IRIS_LIBRARY("iris_net_tls"));
  if (!h) {
    g_iris_tls.state = -1;
    return 0;
  }
  g_iris_tls.listen = (iris_fn_tls_listen_t)iris_tls_sym(h, "iris_net_tls_listen");
  g_iris_tls.listener_port = (iris_fn_tls_listener_port_t)iris_tls_sym(h, "iris_net_tls_listener_port");
  g_iris_tls.accept = (iris_fn_tls_accept_t)iris_tls_sym(h, "iris_net_tls_accept");
  g_iris_tls.connect = (iris_fn_tls_connect_t)iris_tls_sym(h, "iris_net_tls_connect");
  g_iris_tls.read = (iris_fn_tls_read_t)iris_tls_sym(h, "iris_net_tls_read");
  g_iris_tls.write = (iris_fn_tls_write_t)iris_tls_sym(h, "iris_net_tls_write");
  g_iris_tls.peer_sha = (iris_fn_tls_peer_sha_t)iris_tls_sym(h, "iris_net_tls_peer_cert_sha256");
  g_iris_tls.close_stream = (iris_fn_tls_close_t)iris_tls_sym(h, "iris_net_tls_close_stream");
  g_iris_tls.close_listener = (iris_fn_tls_close_t)iris_tls_sym(h, "iris_net_tls_close_listener");

  g_iris_tls.set_timeout = (iris_fn_tls_set_timeout_t)iris_tls_sym(h, "iris_net_tls_set_timeout");

  if (!g_iris_tls.listen || !g_iris_tls.listener_port || !g_iris_tls.accept ||
      !g_iris_tls.connect || !g_iris_tls.read || !g_iris_tls.write ||
      !g_iris_tls.peer_sha || !g_iris_tls.close_stream || !g_iris_tls.close_listener) {
    g_iris_tls.state = -1;
    return 0;
  }
  g_iris_tls.state = 1;
  return 1;
}

int64_t iris_tls_listen(const char *bind_ip, int64_t port, const char *cert_pem,
                        const char *key_pem, const char *client_ca_pem) {
  iris_sandbox_require_conn_open(bind_ip && bind_ip[0] ? bind_ip : "127.0.0.1");
  if (!iris_load_net_tls()) return -1;
  int64_t h = g_iris_tls.listen(bind_ip ? bind_ip : "127.0.0.1", port,
                                cert_pem ? cert_pem : "", key_pem ? key_pem : "",
                                client_ca_pem ? client_ca_pem : "");
  iris_sandbox_track_conn_open(h);
  return h;
}

int64_t iris_tls_listener_port(int64_t listener_handle) {
  if (!iris_load_net_tls()) return -1;
  return g_iris_tls.listener_port(listener_handle);
}

int64_t iris_tls_accept(int64_t listener_handle) {
  iris_sandbox_require_network_enabled();
  if (!iris_load_net_tls()) return -1;
  int64_t h = g_iris_tls.accept(listener_handle);
  iris_sandbox_track_conn_open(h);
  return h;
}

int64_t iris_tls_connect(const char *host, int64_t port, const char *ca_pem,
                         const char *client_cert_pem, const char *client_key_pem) {
  iris_sandbox_require_conn_open(host);
  if (!iris_load_net_tls()) return -1;
  int64_t h = g_iris_tls.connect(host ? host : "", port,
                                 ca_pem ? ca_pem : "",
                                 client_cert_pem ? client_cert_pem : "",
                                 client_key_pem ? client_key_pem : "");
  iris_sandbox_track_conn_open(h);
  return h;
}

char *iris_tls_read(int64_t stream_handle, int64_t max_bytes) {
  iris_sandbox_require_network_enabled();
  if (!iris_load_net_tls() || max_bytes <= 0) return xstrdup("");
  size_t cap = (size_t)(max_bytes > (16 * 1024 * 1024) ? (16 * 1024 * 1024) : max_bytes);
  char *tmp = (char *)malloc(cap + 1);
  if (!tmp) return xstrdup("");
  int64_t n = g_iris_tls.read(stream_handle, (int64_t)cap, tmp, (int64_t)cap + 1);
  if (n <= 0) {
    free(tmp);
    return xstrdup("");
  }
  if ((size_t)n > cap) n = (int64_t)cap;
  char *out = (char *)xmalloc((size_t)n + 1);
  memcpy(out, tmp, (size_t)n);
  out[n] = '\0';
  free(tmp);
  return out;
}

int64_t iris_tls_write(int64_t stream_handle, const char *data) {
  iris_sandbox_require_network_enabled();
  if (!iris_load_net_tls() || !data) return -1;
  return g_iris_tls.write(stream_handle, data, (int64_t)strlen(data));
}

char *iris_tls_peer_cert_sha256(int64_t stream_handle) {
  if (!iris_load_net_tls()) return xstrdup("");
  char buf[128];
  buf[0] = '\0';
  int64_t n = g_iris_tls.peer_sha(stream_handle, buf, (int64_t)sizeof(buf));
  if (n <= 0) return xstrdup("");
  if ((size_t)n >= sizeof(buf)) n = (int64_t)sizeof(buf) - 1;
  buf[n] = '\0';
  return xstrdup(buf);
}

int64_t iris_tls_set_timeout(int64_t stream_handle, int64_t read_ms, int64_t write_ms) {
  iris_sandbox_require_network_enabled();
  if (!iris_load_net_tls() || !g_iris_tls.set_timeout) return -1;
  return g_iris_tls.set_timeout(stream_handle, read_ms, write_ms);
}

int64_t iris_tls_close_stream(int64_t stream_handle) {
  iris_sandbox_track_conn_close(stream_handle);
  if (!iris_load_net_tls()) return -1;
  return g_iris_tls.close_stream(stream_handle);
}

int64_t iris_tls_close_listener(int64_t listener_handle) {
  iris_sandbox_track_conn_close(listener_handle);
  if (!iris_load_net_tls()) return -1;
  return g_iris_tls.close_listener(listener_handle);
}

#else /* __IRIS_WASM_STUB */

int64_t iris_tls_listen(const char *a, int64_t p, const char *c, const char *k, const char *ca) {
  (void)a; (void)p; (void)c; (void)k; (void)ca; return -1;
}
int64_t iris_tls_listener_port(int64_t l) { (void)l; return -1; }
int64_t iris_tls_accept(int64_t l) { (void)l; return -1; }
int64_t iris_tls_connect(const char *h, int64_t p, const char *ca, const char *cc, const char *ck) {
  (void)h; (void)p; (void)ca; (void)cc; (void)ck; return -1;
}
char *iris_tls_read(int64_t s, int64_t m) { (void)s; (void)m; return xstrdup(""); }
int64_t iris_tls_write(int64_t s, const char *d) { (void)s; (void)d; return -1; }
char *iris_tls_peer_cert_sha256(int64_t s) { (void)s; return xstrdup(""); }
int64_t iris_tls_set_timeout(int64_t s, int64_t r, int64_t w) { (void)s; (void)r; (void)w; return -1; }
int64_t iris_tls_close_stream(int64_t s) { (void)s; return -1; }
int64_t iris_tls_close_listener(int64_t l) { (void)l; return -1; }

#endif

/* ── HTTP for async tasks ──────────────────────────────────────────────────── */

#ifndef __IRIS_WASM_STUB

static pthread_mutex_t http_inboxes_mu = PTHREAD_MUTEX_INITIALIZER;
static HttpInbox *http_inboxes = NULL; /* one per connection being read */

/* Takes the inbox of `conn` off the list. */
static HttpInbox *http_inbox_take(int64_t conn) {
  pthread_mutex_lock(&http_inboxes_mu);
  HttpInbox **at = &http_inboxes;
  while (*at && (*at)->conn != conn)
    at = &(*at)->next;
  HttpInbox *in = *at;
  if (in)
    *at = in->next;
  pthread_mutex_unlock(&http_inboxes_mu);
  return in;
}

static void http_inbox_drop(int64_t conn) {
  HttpInbox *in = http_inbox_take(conn);
  if (in) {
    xfree(in->msg);
    xfree(in);
  }
}

/* What to send for a request, "" for a method or URL that is none. */
char *iris_http_request_text(const char *method, const char *url_text,
                             const char *body, const char *headers) {
  HttpUrl url;
  if (!method || !http_is_method(method) || !http_parse_url(url_text, &url))
    return http_text("", 0);
  size_t body_len = strlen(body);
  char *head = http_request_head(method, &url, headers, body_len);
  size_t head_len = strlen(head);
  char *text = (char *)xmalloc(head_len + body_len + 1);
  memcpy(text, head, head_len);
  memcpy(text + head_len, body, body_len + 1);
  xfree(head);
  http_url_free(&url);
  return text;
}

char *iris_http_url_host(const char *url_text) {
  HttpUrl url;
  if (!http_parse_url(url_text, &url))
    return http_text("", 0);
  char *host = http_text(url.host, strlen(url.host));
  http_url_free(&url);
  return host;
}

int64_t iris_http_url_port(const char *url_text) {
  HttpUrl url;
  if (!http_parse_url(url_text, &url))
    return -1;
  http_url_free(&url);
  return url.port;
}

/* Reads once from a connection that has something to read (`late`: that had
 * nothing in time). 1 when the response is over: `iris_http_response` has it. */
int64_t iris_http_receive(int64_t conn, int64_t is_head, int64_t late) {
  iris_sandbox_require_network_enabled();
  HttpInbox *in = http_inbox_take(conn);
  if (!in) {
    in = (HttpInbox *)xmalloc(sizeof(HttpInbox));
    memset(in, 0, sizeof(*in));
    in->conn = conn;
  }
  http_inbox_room(in);
  int64_t got = late ? -1
                     : tcp_recv_bounded(conn, in->msg + in->len,
                                        (int64_t)(in->cap - in->len - 1));
  int over = http_inbox_add(in, got, is_head != 0);
  pthread_mutex_lock(&http_inboxes_mu);
  in->next = http_inboxes;
  http_inboxes = in;
  pthread_mutex_unlock(&http_inboxes_mu);
  return over;
}

/* The body of a response that is over; its status is `iris_http_last_status`. */
char *iris_http_response(int64_t conn) {
  HttpInbox *in = http_inbox_take(conn);
  iris_http_status = in ? in->status : 0;
  char *body = in ? in->msg : http_text("", 0);
  if (in)
    xfree(in);
  return body;
}

#else /* __IRIS_WASM_STUB */

char *iris_http_request_text(const char *m, const char *u, const char *b, const char *h) {
  (void)m; (void)u; (void)b; (void)h; return xstrdup("");
}
char *iris_http_url_host(const char *u) { (void)u; return xstrdup(""); }
int64_t iris_http_url_port(const char *u) { (void)u; return -1; }
int64_t iris_http_receive(int64_t c, int64_t h, int64_t l) { (void)c; (void)h; (void)l; return 1; }
char *iris_http_response(int64_t c) { (void)c; return xstrdup(""); }

#endif

/* ── Reading HTTP requests ─────────────────────────────────────────────────── */

/* The status of the last `iris_http_read_request` of this thread. */
static IRIS_THREAD_LOCAL int64_t iris_http_request_status_now = 0;
int64_t iris_http_request_status(void) { return iris_http_request_status_now; }

#ifndef __IRIS_WASM_STUB

/* Reads at most `cap` bytes; `peek` leaves them in the socket. */
static int64_t http_server_receive(int64_t conn, int tls, char *buf, size_t cap,
                                   int peek) {
  if (tls)
    return iris_load_net_tls()
               ? g_iris_tls.read(conn, (int64_t)cap, buf, (int64_t)cap)
               : -1;
#ifdef _WIN32
  return iris_load_ws2()
             ? p_recv((SOCKET)conn, buf, (int)cap, peek ? MSG_PEEK : 0)
             : -1;
#else
  return recv((int)conn, buf, cap, peek ? MSG_PEEK : 0);
#endif
}

static int http_server_fill(int64_t conn, int tls, char *buf, size_t len) {
  while (len > 0) {
    int64_t got = http_server_receive(conn, tls, buf, len, 0);
    if (got <= 0)
      return 0;
    buf += got;
    len -= (size_t)got;
  }
  return 1;
}

/* Reads the head of the next request into `*msg` and gives its length; 0 when
 * the connection ended first, -1 when the head is too long. Nothing after the
 * head is taken from the connection. */
static int64_t http_server_head(int64_t conn, int tls, char **msg) {
  size_t cap = 4096, len = 0;
  *msg = (char *)xmalloc(cap);
  for (;;) {
    if (len > 65536)
      return -1;
    if (cap - len < 2049)
      *msg = (char *)xrealloc(*msg, cap *= 2);
    /* A TLS stream cannot be peeked at: one byte at a time comes out of its
     * buffer. */
    int64_t got =
        http_server_receive(conn, tls, *msg + len, tls ? 1 : 2048, !tls);
    if (got <= 0)
      return 0;
    size_t from = len > 3 ? len - 3 : 0;
    size_t end = http_head_end(*msg + from, len + (size_t)got - from);
    size_t take = end ? from + end - len : (size_t)got;
    if (!tls && !http_server_fill(conn, tls, *msg + len, take))
      return 0;
    len += take;
    /* Empty lines before a request do not count. */
    size_t blank = 0;
    while (blank < len && ((*msg)[blank] == '\r' || (*msg)[blank] == '\n'))
      blank++;
    if (blank) {
      len -= blank;
      memmove(*msg, *msg + blank, len);
    }
    if (end && len > 0)
      return (int64_t)len;
  }
}

/* The next whole request on a connection (`tls`: of `iris_tls_accept`), or ""
 * with the reason in `iris_http_request_status`: 0 when the connection ended
 * or stayed quiet, else the status to answer with: 400 for one that is not
 * HTTP or was cut short, 411 for a body without `Content-Length`, 413 for one
 * longer than `max_body`, 431 for a head over 64 KB. 200 is a request. */
char *iris_http_read_request(int64_t conn, int64_t tls, int64_t max_body) {
  iris_sandbox_require_network_enabled();
  char *msg = NULL;
  int64_t head = http_server_head(conn, tls != 0, &msg);
  int64_t status = 200;
  size_t len = 0, unused = 0;
  if (head <= 0) {
    status = head < 0 ? 431 : 0;
  } else {
    int64_t length = http_content_length(msg, (size_t)head);
    len = (size_t)head;
    if (http_header(msg, len, "transfer-encoding", &unused)) {
      status = 411;
    } else if (length == -2) {
      status = 400;
    } else if (length > max_body) {
      status = 413;
    } else if (length > 0) {
      const char *expect = http_header(msg, len, "expect", &unused);
      if (expect && unused == 12 && http_same(expect, "100-continue", 12)) {
        static const char go[] = "HTTP/1.1 100 Continue\r\n\r\n";
        if (tls)
          (void)g_iris_tls.write(conn, go, (int64_t)sizeof(go) - 1);
        else
          (void)tcp_send_all(conn, go, sizeof(go) - 1);
      }
      msg = (char *)xrealloc(msg, len + (size_t)length + 1);
      if (http_server_fill(conn, tls != 0, msg + len, (size_t)length))
        len += (size_t)length;
      else
        status = 400;
    }
  }
  iris_http_request_status_now = status;
  char *request = http_text(msg, status == 200 ? len : 0);
  xfree(msg);
  return request;
}

/* Closes a served connection. Closing with input unread resets it, and the
 * client may lose the answer it was just sent: when its request was `refused`
 * or it sent more than was read, what still comes goes by first, for at most a
 * second and 1 MB. */
int64_t iris_http_end(int64_t conn, int64_t refused) {
  int quiet = 0, ready = 0;
  if (!refused)
    (void)iris_sockets_poll_events(&conn, &quiet, &ready, 1, 0);
  if (refused || ready) {
#ifdef _WIN32
    if (iris_load_ws2())
      p_shutdown((SOCKET)conn, SD_SEND);
#else
    shutdown((int)conn, SHUT_WR);
#endif
    char past[8192];
    int64_t end = iris_now_ms() + 1000, left = 1 << 20, got = 1;
    while (got > 0 && left > 0) {
      int64_t wait = end - iris_now_ms();
      if (wait <= 0 || iris_tcp_set_timeout(conn, wait < 1000 ? wait : 1000, 1000) != 0)
        break;
      got = http_server_receive(conn, 0, past, sizeof(past), 0);
      left -= got;
    }
  }
  iris_tcp_close(conn);
  return 0;
}

/* The read (or write) timeout of a connection in milliseconds, 0 for none. */
int64_t iris_tcp_timeout_ms(int64_t conn, int64_t writing) {
#ifdef _WIN32
  DWORD ms = 0;
  int len = (int)sizeof(ms);
  iris_fn_getsockopt_t p_getsockopt = iris_load_getsockopt();
  if (!p_getsockopt ||
      p_getsockopt((SOCKET)conn, SOL_SOCKET, writing ? SO_SNDTIMEO : SO_RCVTIMEO,
                   (char *)&ms, &len) != 0)
    return 0;
  return (int64_t)ms;
#else
  struct timeval tv = {0};
  socklen_t len = (socklen_t)sizeof(tv);
  if (getsockopt((int)conn, SOL_SOCKET, writing ? SO_SNDTIMEO : SO_RCVTIMEO,
                 &tv, &len) != 0)
    return 0;
  return (int64_t)tv.tv_sec * 1000 + (int64_t)tv.tv_usec / 1000;
#endif
}

#else /* __IRIS_WASM_STUB */

char *iris_http_read_request(int64_t conn, int64_t tls, int64_t max_body) {
  (void)conn; (void)tls; (void)max_body; return xstrdup("");
}
int64_t iris_http_end(int64_t conn, int64_t refused) { (void)conn; (void)refused; return 0; }
int64_t iris_tcp_timeout_ms(int64_t conn, int64_t writing) {
  (void)conn; (void)writing; return 0;
}

#endif

/* ── Native std.evolve host loader (lazy iris_evolve_host, fail-closed) ──── */

#ifndef __IRIS_WASM_STUB

typedef int64_t (*iris_fn_ev_open_t)(const char *, const char *, const char *, const char *, const char *);
typedef char *(*iris_fn_ev_call_t)(int64_t, const char *, const char *);
typedef char *(*iris_fn_ev_propose_t)(int64_t, const char *);
typedef char *(*iris_fn_ev_judge_t)(int64_t, const char *, int64_t);
typedef char *(*iris_fn_ev_report_t)(int64_t, double);
typedef char *(*iris_fn_ev_rollback_t)(int64_t);
typedef int64_t (*iris_fn_ev_gen_t)(int64_t);
typedef char *(*iris_fn_ev_audit_t)(const char *);
typedef int64_t (*iris_fn_ev_close_t)(int64_t);
typedef void (*iris_fn_ev_free_t)(char *);

static struct {
  int state; /* 0 = unloaded, 1 = loaded, -1 = missing/disabled */
  iris_fn_ev_open_t open;
  iris_fn_ev_call_t call;
  iris_fn_ev_propose_t propose;
  iris_fn_ev_judge_t judge;
  iris_fn_ev_report_t report;
  iris_fn_ev_rollback_t rollback;
  iris_fn_ev_gen_t generation;
  iris_fn_ev_audit_t audit_verify;
  iris_fn_ev_close_t close;
  iris_fn_ev_free_t free_str;
} g_iris_evolve = {0};

static int iris_load_evolve_host(void) {
  if (g_iris_evolve.state == 1) return 1;
  if (g_iris_evolve.state == -1) return 0;

  void *h = iris_open_helper("IRIS_EVOLVE_LIB", IRIS_LIBRARY("iris_evolve_host"));
  if (!h) {
    g_iris_evolve.state = -1;
    return 0;
  }
  g_iris_evolve.open = (iris_fn_ev_open_t)iris_tls_sym(h, "iris_evolve_host_open");
  g_iris_evolve.call = (iris_fn_ev_call_t)iris_tls_sym(h, "iris_evolve_host_call");
  g_iris_evolve.propose = (iris_fn_ev_propose_t)iris_tls_sym(h, "iris_evolve_host_propose");
  g_iris_evolve.judge = (iris_fn_ev_judge_t)iris_tls_sym(h, "iris_evolve_host_judge");
  g_iris_evolve.report = (iris_fn_ev_report_t)iris_tls_sym(h, "iris_evolve_host_report");
  g_iris_evolve.rollback = (iris_fn_ev_rollback_t)iris_tls_sym(h, "iris_evolve_host_rollback");
  g_iris_evolve.generation = (iris_fn_ev_gen_t)iris_tls_sym(h, "iris_evolve_host_generation");
  g_iris_evolve.audit_verify = (iris_fn_ev_audit_t)iris_tls_sym(h, "iris_evolve_host_audit_verify");
  g_iris_evolve.close = (iris_fn_ev_close_t)iris_tls_sym(h, "iris_evolve_host_close");
  g_iris_evolve.free_str = (iris_fn_ev_free_t)iris_tls_sym(h, "iris_evolve_host_free_str");

  if (!g_iris_evolve.open || !g_iris_evolve.call || !g_iris_evolve.propose ||
      !g_iris_evolve.judge || !g_iris_evolve.report ||
      !g_iris_evolve.rollback || !g_iris_evolve.generation ||
      !g_iris_evolve.audit_verify || !g_iris_evolve.close || !g_iris_evolve.free_str) {
    g_iris_evolve.state = -1;
    return 0;
  }
  g_iris_evolve.state = 1;
  return 1;
}

static char *iris_evolve_take_cstr(char *foreign, const char *fallback) {
  if (!foreign) return xstrdup(fallback);
  char *copy = xstrdup(foreign);
  g_iris_evolve.free_str(foreign);
  return copy;
}

int64_t iris_evolve_open(const char *manifest_json, const char *baseline_source,
                         const char *constitution_text, const char *scenarios_json,
                         const char *audit_path) {
  if (!iris_load_evolve_host()) return -2; /* no library */
  return g_iris_evolve.open(
      manifest_json ? manifest_json : "",
      baseline_source ? baseline_source : "",
      constitution_text ? constitution_text : "",
      scenarios_json ? scenarios_json : "",
      audit_path ? audit_path : "");
}
char *iris_evolve_call(int64_t handle, const char *gateway, const char *input_json) {
  if (!iris_load_evolve_host()) {
    return xstrdup("{\"ok\":false,\"error\":\"std.evolve host library unavailable\"}");
  }
  return iris_evolve_take_cstr(
      g_iris_evolve.call(handle, gateway ? gateway : "", input_json ? input_json : ""),
      "{\"ok\":false,\"error\":\"evolve call failed\"}");
}
char *iris_evolve_propose(int64_t handle, const char *candidate_source) {
  if (!iris_load_evolve_host()) {
    return xstrdup("{\"promoted\":false,\"gate\":\"host_required\",\"detail\":\"std.evolve host library unavailable\"}");
  }
  return iris_evolve_take_cstr(
      g_iris_evolve.propose(handle, candidate_source ? candidate_source : ""),
      "{\"promoted\":false,\"gate\":\"runtime\",\"detail\":\"evolve propose failed\"}");
}
char *iris_evolve_judge(int64_t handle, const char *judge_source, int64_t trials) {
  if (!iris_load_evolve_host()) {
    return xstrdup("{\"ok\":false,\"error\":\"std.evolve host library unavailable\"}");
  }
  return iris_evolve_take_cstr(
      g_iris_evolve.judge(handle, judge_source ? judge_source : "", trials),
      "{\"ok\":false,\"error\":\"evolve judge failed\"}");
}
char *iris_evolve_report(int64_t handle, double cost) {
  if (!iris_load_evolve_host()) {
    return xstrdup("{\"ok\":false,\"error\":\"std.evolve host library unavailable\"}");
  }
  return iris_evolve_take_cstr(
      g_iris_evolve.report(handle, cost),
      "{\"ok\":false,\"error\":\"evolve report failed\"}");
}
char *iris_evolve_rollback(int64_t handle) {
  if (!iris_load_evolve_host()) {
    return xstrdup("{\"rolled_back\":false,\"error\":\"std.evolve host library unavailable\"}");
  }
  return iris_evolve_take_cstr(
      g_iris_evolve.rollback(handle),
      "{\"rolled_back\":false,\"error\":\"evolve rollback failed\"}");
}
int64_t iris_evolve_generation(int64_t handle) {
  if (!iris_load_evolve_host()) return -1;
  return g_iris_evolve.generation(handle);
}
char *iris_evolve_audit_verify(const char *audit_path) {
  if (!iris_load_evolve_host()) {
    return xstrdup("{\"ok\":false,\"error\":\"std.evolve host library unavailable\"}");
  }
  return iris_evolve_take_cstr(
      g_iris_evolve.audit_verify(audit_path ? audit_path : ""),
      "{\"ok\":false,\"error\":\"audit verify failed\"}");
}
int64_t iris_evolve_close(int64_t handle) {
  if (!iris_load_evolve_host()) return -1;
  return g_iris_evolve.close(handle);
}

#else

int64_t iris_evolve_open(const char *manifest_json, const char *baseline_source,
                         const char *constitution_text, const char *scenarios_json,
                         const char *audit_path) {
  (void)manifest_json; (void)baseline_source; (void)constitution_text;
  (void)scenarios_json; (void)audit_path;
  return -2;
}
char *iris_evolve_call(int64_t handle, const char *gateway, const char *input_json) {
  (void)handle; (void)gateway; (void)input_json;
  return xstrdup("{\"ok\":false,\"error\":\"std.evolve requires the IRIS host runtime or iris evolve-serve\"}");
}
char *iris_evolve_propose(int64_t handle, const char *candidate_source) {
  (void)handle; (void)candidate_source;
  return xstrdup("{\"promoted\":false,\"gate\":\"host_required\",\"detail\":\"std.evolve requires the IRIS host runtime or iris evolve-serve\"}");
}
char *iris_evolve_judge(int64_t handle, const char *judge_source, int64_t trials) {
  (void)handle; (void)judge_source; (void)trials;
  return xstrdup("{\"ok\":false,\"error\":\"std.evolve requires the IRIS host runtime or iris evolve-serve\"}");
}
char *iris_evolve_report(int64_t handle, double cost) {
  (void)handle; (void)cost;
  return xstrdup("{\"ok\":false,\"error\":\"std.evolve requires the IRIS host runtime or iris evolve-serve\"}");
}
char *iris_evolve_rollback(int64_t handle) {
  (void)handle;
  return xstrdup("{\"rolled_back\":false,\"error\":\"std.evolve requires the IRIS host runtime or iris evolve-serve\"}");
}
int64_t iris_evolve_generation(int64_t handle) {
  (void)handle;
  return -1;
}
char *iris_evolve_audit_verify(const char *audit_path) {
  (void)audit_path;
  return xstrdup("{\"ok\":false,\"error\":\"std.evolve requires the IRIS host runtime or iris evolve-serve\"}");
}
int64_t iris_evolve_close(int64_t handle) {
  (void)handle;
  return -1;
}

#endif

#endif /* IRIS_EXT_RUNTIME_H */
