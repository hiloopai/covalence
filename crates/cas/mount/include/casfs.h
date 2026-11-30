/* Covalence control ABI v1. All integers in a frame are little endian.
 * Zero the complete request, including padding. No native pointers or FDs.
 * Experimental type 0xc7: not listed in Linux v6.12.117
 * Documentation/userspace-api/ioctl/ioctl-number.rst (0xca is occupied).
 */
#ifndef COVALENCE_CASFS_H
#define COVALENCE_CASFS_H

#include <linux/ioctl.h>
#include <stdint.h>

#define CASFS_VERSION 1u
#define CASFS_FRAME_SIZE 512u
struct cov_frame { uint8_t bytes[CASFS_FRAME_SIZE]; };
#define CASFS_GET_INFO _IOWR(0xc7, 1, struct cov_frame)
#define CASFS_FORK     _IOWR(0xc7, 2, struct cov_frame)
#define CASFS_APPLY    _IOWR(0xc7, 3, struct cov_frame)
#define CASFS_SNAPSHOT _IOWR(0xc7, 4, struct cov_frame)

/* v2: canonical workspace bytes are in journal (hex display) order. */
#define CASFS_VERSION_V2 2u
#define CASFS_INFO_V2     _IOWR(0xc7, 5, struct cov_frame)
#define CASFS_FORK_V2     _IOWR(0xc7, 6, struct cov_frame)
#define CASFS_SNAPSHOT_V2 _IOWR(0xc7, 7, struct cov_frame)
#define CASFS_RELEASE_CHILD_V2 _IOWR(0xc7, 8, struct cov_frame) /* child ID at 32, zero request ID */
#define CASFS_INFO_V2_WORKSPACE 192u /* 16 bytes; v1 short slot is zero */
#define CASFS_INFO_V2_RETRY_SECS 208u /* u64, zero when durable controls unavailable */
#define CASFS_FORK_CURRENT 2u /* v2 only, capture live parent cut */
#define CASFS_FORK_V2_WORKSPACE 32u /* 16 bytes */
#define CASFS_FORK_V2_TICKET 48u /* u64, redeem to receive mounted root FD */
#define CASFS_REDEEM_CHILD 3u /* authenticated socket, u64 ticket and parent FD */
#define CASFS_RELEASE_CHILD 4u /* authenticated socket, 16-byte child ID and parent FD */

/* Authenticated socket service operations, never ioctl numbers. */
#define CASFS_ACQUIRE_ROOT 0u
#define CASFS_REGISTER_BATCH 1u
#define CASFS_REGISTER_DIRECTORY 2u

/* Header offsets and widths; the reply echoes this header. */
#define CASFS_H_VERSION 0u     /* u16 */
#define CASFS_H_SIZE 2u        /* u16 */
#define CASFS_H_FLAGS 4u       /* u32, zero */
#define CASFS_H_REQUEST_ID 8u  /* 16 opaque bytes; nonzero except GET_INFO */
#define CASFS_H_RESERVED 24u   /* 8 zero bytes */

/* A CID slot is one length byte, canonical binary CIDv1, then zero padding. */
#define CASFS_CID_SLOT 64u
#define CASFS_PROFILE_SOURCE_V1 1u
#define CASFS_PROFILE_MEMORY_V1 2u /* volatile fixtures only */
#define CASFS_PROFILE_TIMES_V2  3u /* vc.cov.fs.x2.times.c20.f10 */
#define CASFS_PROFILE_WORKER_V3 4u /* vc.cov.fs.x3.worker.c20.f10 */
#define CASFS_PROFILE_TIMES_32K_V2 5u /* vc.cov.fs.x2.times.c15.f10 */
#define CASFS_READ_ONLY 0u
#define CASFS_PRIVATE_COW 1u
#define CASFS_CAP_FORK 1u
#define CASFS_CAP_APPLY 2u
#define CASFS_CAP_SNAPSHOT 4u

/* GET_INFO reply; request payload is empty. */
#define CASFS_INFO_MODE 32u     /* u32 */
#define CASFS_INFO_PROFILE 36u  /* u32 */
#define CASFS_INFO_REV 40u      /* u64 */
#define CASFS_INFO_CAPS 48u     /* u64 */
#define CASFS_INFO_ORIGIN 56u   /* CID slot */
#define CASFS_INFO_WORKSPACE 120u /* u64; zero for an immutable origin */
#define CASFS_INFO_PROFILE_ID 128u /* 64 bytes: u8 length + ASCII + zeros */

/* FORK request: registered destination and authorized immutable root. */
#define CASFS_FORK_DEST 32u     /* u64 */
#define CASFS_FORK_ROOT 40u     /* CID slot */
#define CASFS_FORK_AT 104u      /* u32: 0 = tree CID, 1 = sealed receipt ID */
#define CASFS_FORK_RECEIPT 112u /* opaque 16 bytes; unused alternative is zero */
/* FORK reply: workspace and one-shot handle for mounting the result. */
#define CASFS_FORK_WORKSPACE 32u /* u64 */
#define CASFS_FORK_TICKET 40u    /* u64 */

/* APPLY request and reply. */
#define CASFS_APPLY_EXPECT 32u /* u64 */
#define CASFS_APPLY_BATCH 40u  /* u64, registered handle */
#define CASFS_APPLY_REV 32u    /* u64, reply */

/* SNAPSHOT request. The reply repeats the selection and durability. */
#define CASFS_SNAP_BASIS 32u       /* u32 */
#define CASFS_SNAP_DURABILITY 36u  /* u32 */
#define CASFS_ORIGIN 1u
#define CASFS_PREVIOUS 2u
#define CASFS_BOTH 3u
#define CASFS_SYNTHETIC 0u /* test protocol, no storage guarantee */
#define CASFS_LOCAL 1u
#define CASFS_HOSTED 2u
#define CASFS_SNAP_STATE 40u       /* u32 */
#define CASFS_SEALED 1u
#define CASFS_PENDING 2u
#define CASFS_SNAP_CUT 48u         /* u64, sealed only */
#define CASFS_SNAP_EXPIRY 48u      /* u64, pending only: Unix seconds */
#define CASFS_SNAP_TREE 56u          /* CID slot; remaining slots absent if pending */
#define CASFS_SNAP_ORIGIN_BASIS 120u /* absent pairs are all-zero slots */
#define CASFS_SNAP_ORIGIN_DELTA 184u
#define CASFS_SNAP_PREV_BASIS 248u
#define CASFS_SNAP_PREV_DELTA 312u
#define CASFS_SNAP_VERSION 376u          /* u64, sealed */
#define CASFS_SNAP_PENDING_CUT 376u      /* u64, pending */
#define CASFS_SNAP_PREVIOUS_VERSION 384u /* u64, sealed */
#define CASFS_SNAP_PROFILE 392u          /* u32, same codes as INFO */
#define CASFS_SNAP_RETENTION 396u        /* u32, 1 = pin, 2 = lease */
#define CASFS_SNAP_RETAINED_BY 400u      /* opaque 16-byte pin or u64 Unix expiry */
#define CASFS_SNAP_ACHIEVED 416u         /* u32, achieved durability, sealed only */
#define CASFS_SNAP_PROFILE_ID 424u       /* 64-byte profile ID, as in INFO */

#define CASFS_TICKET_TTL_SECS 60u
#define CASFS_MAX_BATCH_BYTES 65536u

/* Batch v1: u16 version=1, u16 count (1..256); then count records:
 * u8 opcode, u8 flags, u16 path_length, u32 value_length, path, value.
 * Only ATTACH accepts flag bit 0 (executable); all other bits are zero.
 * No alignment padding, trailing bytes, or implicit NUL terminators.
 * Paths are relative byte components; see docs/control-abi.md for bounds.
 */
#define CASFS_EDIT_PUT 1u        /* raw contents */
#define CASFS_EDIT_DELETE 2u     /* empty */
#define CASFS_EDIT_RENAME 3u     /* destination path */
#define CASFS_EDIT_CHMOD_EXEC 4u /* one byte: 0 or 1 */
#define CASFS_EDIT_SYMLINK 5u    /* raw target */
#define CASFS_EDIT_MKDIR 6u      /* empty */
#define CASFS_EDIT_ATTACH 7u     /* raw binary file CID (not a CID slot) */

#endif
