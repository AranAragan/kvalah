#include <arpa/inet.h>
#include <libproc.h>
#include <netinet/tcp_fsm.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/proc_info.h>
#include <unistd.h>

enum { MAX_PROCESSES = 4096, MAX_DESCRIPTORS = 16384 };

struct endpoint {
    uint32_t address;
    uint16_t port;
    uint32_t peer_address;
    uint16_t peer_port;
};

static bool matches_socket(int pid, int fd, const struct endpoint *target) {
    struct socket_fdinfo socket = {0};
    if (proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, &socket, sizeof(socket)) != sizeof(socket) ||
        socket.psi.soi_kind != SOCKINFO_TCP ||
        socket.psi.soi_family != AF_INET ||
        socket.psi.soi_protocol != IPPROTO_TCP) {
        return false;
    }
    const struct tcp_sockinfo *tcp = &socket.psi.soi_proto.pri_tcp;
    const struct in_sockinfo *ip = &tcp->tcpsi_ini;
    if (ntohs((uint16_t)ip->insi_lport) != target->port) {
        return false;
    }
    const uint32_t address = ntohl(ip->insi_laddr.ina_46.i46a_addr4.s_addr);
    if (target->peer_port == 0) {
        return tcp->tcpsi_state == TCPS_LISTEN &&
            (address == target->address || address == INADDR_ANY);
    }
    return tcp->tcpsi_state == TCPS_ESTABLISHED &&
        address == target->address &&
        ntohs((uint16_t)ip->insi_fport) == target->peer_port &&
        ntohl(ip->insi_faddr.ina_46.i46a_addr4.s_addr) == target->peer_address;
}

static int matching_descriptor(int pid, const struct endpoint *target) {
    const int size = proc_pidinfo(pid, PROC_PIDLISTFDS, 0, NULL, 0);
    if (size <= 0 || size > (MAX_DESCRIPTORS - 16) * (int)sizeof(struct proc_fdinfo)) {
        return -1;
    }
    const int capacity = size + 16 * sizeof(struct proc_fdinfo);
    struct proc_fdinfo *descriptors = malloc((size_t)capacity);
    if (descriptors == NULL) {
        return -1;
    }
    const int bytes = proc_pidinfo(pid, PROC_PIDLISTFDS, 0, descriptors, capacity);
    int match = -1;
    if (bytes > 0 && bytes < capacity && bytes % sizeof(*descriptors) == 0) {
        for (size_t index = 0; index < (size_t)bytes / sizeof(*descriptors); index++) {
            if (descriptors[index].proc_fdtype == PROX_FDTYPE_SOCKET &&
                matches_socket(pid, descriptors[index].proc_fd, target)) {
                match = descriptors[index].proc_fd;
                break;
            }
        }
    }
    free(descriptors);
    return match;
}

static uint64_t process_generation(int pid, uid_t uid) {
    struct proc_bsdinfo bsd = {0};
    if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &bsd, sizeof(bsd)) != sizeof(bsd) ||
        bsd.pbi_pid != (uint32_t)pid || bsd.pbi_uid != uid ||
        bsd.pbi_start_tvusec >= 1000000 ||
        bsd.pbi_start_tvsec > (UINT64_MAX - bsd.pbi_start_tvusec) / 1000000) {
        return 0;
    }
    return bsd.pbi_start_tvsec * 1000000 + bsd.pbi_start_tvusec;
}

// The SDK describes these structures on both Apple Silicon and Intel.
// An accepted TCP four-tuple binds the actual peer, in addition to the listener lookup.
int kvalah_macos_loopback_owner(
    uint32_t address, uint16_t port, uint32_t peer_address, uint16_t peer_port,
    uint32_t *owner_pid, uint64_t *created, char *executable, size_t executable_capacity
) {
    if ((address >> 24) != 127 || port == 0 ||
        (peer_port != 0 && (peer_address >> 24) != 127)) {
        return 0;
    }
    const struct endpoint target = {address, port, peer_address, peer_port};
    const uid_t uid = geteuid();
    int pids[MAX_PROCESSES];
    const int bytes = proc_listpids(PROC_UID_ONLY, uid, pids, sizeof(pids));
    if (bytes <= 0 || (size_t)bytes >= sizeof(pids) || bytes % sizeof(int) != 0) {
        return 0;
    }
    int owner = 0;
    int owner_fd = -1;
    uint64_t generation = 0;
    for (size_t index = 0; index < (size_t)bytes / sizeof(int); index++) {
        const int pid = pids[index];
        if (pid <= 0 || pid == owner) {
            continue;
        }
        const uint64_t observed = process_generation(pid, uid);
        if (observed == 0) {
            continue;
        }
        const int fd = matching_descriptor(pid, &target);
        if (fd < 0 || process_generation(pid, uid) != observed) {
            continue;
        }
        if (owner != 0) {
            return 0;
        }
        owner = pid;
        owner_fd = fd;
        generation = observed;
    }
    if (owner == 0) {
        return 0;
    }
    char executable_path[PROC_PIDPATHINFO_MAXSIZE] = {0};
    if (proc_pidpath(owner, executable_path, sizeof(executable_path)) <= 0 ||
        executable_path[sizeof(executable_path) - 1] != '\0' ||
        !matches_socket(owner, owner_fd, &target) ||
        process_generation(owner, uid) != generation) {
        return 0;
    }
    const char *basename = strrchr(executable_path, '/');
    if (basename == NULL || basename[1] == '\0') {
        return 0;
    }
    const size_t length = strlen(++basename);
    if (length >= executable_capacity) {
        return 0;
    }
    memcpy(executable, basename, length + 1);
    *owner_pid = (uint32_t)owner;
    *created = generation;
    return 1;
}
