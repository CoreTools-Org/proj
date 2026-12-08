#ifndef PROJFS_BRIDGING_HEADER_H
#define PROJFS_BRIDGING_HEADER_H

#include <stdint.h>
#include <mach/mach.h>
#include <bootstrap.h>
#include <sys/fileport.h>

#define PROJ_HELLO_ID 0x70726f6a
#define PROJ_HELLO_REPLY_ID 0x70726f6b

static inline kern_return_t proj_lookup_service(const char *name, mach_port_t *port) {
    return bootstrap_look_up(bootstrap_port, name, port);
}

static inline void proj_release_send_right(mach_port_t port) {
    if (port != MACH_PORT_NULL) {
        mach_port_deallocate(mach_task_self(), port);
    }
}

// sends hello to send_port and waits for the reply carrying a fileport right
static inline kern_return_t proj_hello_exchange(mach_port_t send_port, uint32_t timeout_ms, mach_port_t *fileport) {
    mach_port_t reply_port = MACH_PORT_NULL;
    kern_return_t kr = mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &reply_port);
    if (kr != KERN_SUCCESS) {
        return kr;
    }

    mach_msg_header_t hello;
    hello.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
    hello.msgh_size = sizeof(hello);
    hello.msgh_remote_port = send_port;
    hello.msgh_local_port = reply_port;
    hello.msgh_voucher_port = MACH_PORT_NULL;
    hello.msgh_id = PROJ_HELLO_ID;
    kr = mach_msg(&hello, MACH_SEND_MSG | MACH_SEND_TIMEOUT, sizeof(hello), 0, MACH_PORT_NULL, timeout_ms, MACH_PORT_NULL);
    if (kr != KERN_SUCCESS) {
        mach_port_mod_refs(mach_task_self(), reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
        return kr;
    }

    struct {
        mach_msg_header_t head;
        mach_msg_body_t body;
        mach_msg_port_descriptor_t port;
        mach_msg_max_trailer_t trailer;
    } reply;
    kr = mach_msg(&reply.head, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof(reply), reply_port, timeout_ms, MACH_PORT_NULL);
    mach_port_mod_refs(mach_task_self(), reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
    if (kr != KERN_SUCCESS) {
        return kr;
    }

    boolean_t valid = (reply.head.msgh_bits & MACH_MSGH_BITS_COMPLEX) != 0
        && reply.head.msgh_id == PROJ_HELLO_REPLY_ID
        && reply.body.msgh_descriptor_count == 1
        && reply.port.type == MACH_MSG_PORT_DESCRIPTOR
        && reply.port.name != MACH_PORT_NULL;
    if (!valid) {
        mach_msg_destroy(&reply.head);
        return KERN_INVALID_ARGUMENT;
    }
    *fileport = reply.port.name;
    return KERN_SUCCESS;
}

#endif
