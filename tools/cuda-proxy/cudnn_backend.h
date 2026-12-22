/* Backend attributes have the same SDK ABI in the guest and worker. Handle
 * and descriptor arrays are translated separately from primitive values. */
#ifndef REMU_CUDNN_BACKEND_H
#define REMU_CUDNN_BACKEND_H
#include <cudnn.h>
#include <stdbool.h>
#include <stdint.h>

static inline size_t remu_backend_element_size(cudnnBackendAttributeType_t type)
{
    switch (type) {
    case CUDNN_TYPE_HANDLE: case CUDNN_TYPE_BACKEND_DESCRIPTOR: case CUDNN_TYPE_VOID_PTR:
        return sizeof(uint64_t);
    case CUDNN_TYPE_BOOLEAN: return sizeof(bool);
    case CUDNN_TYPE_INT64: return sizeof(int64_t);
    case CUDNN_TYPE_FLOAT: return sizeof(float);
    case CUDNN_TYPE_DOUBLE: return sizeof(double);
    case CUDNN_TYPE_DATA_TYPE: case CUDNN_TYPE_CONVOLUTION_MODE: case CUDNN_TYPE_HEUR_MODE:
    case CUDNN_TYPE_KNOB_TYPE: case CUDNN_TYPE_NAN_PROPOGATION: case CUDNN_TYPE_NUMERICAL_NOTE:
    case CUDNN_TYPE_LAYOUT_TYPE: case CUDNN_TYPE_ATTRIB_NAME: case CUDNN_TYPE_POINTWISE_MODE:
    case CUDNN_TYPE_GENSTATS_MODE: case CUDNN_TYPE_BN_FINALIZE_STATS_MODE:
    case CUDNN_TYPE_REDUCTION_OPERATOR_TYPE: case CUDNN_TYPE_BEHAVIOR_NOTE:
#if CUDNN_MAJOR >= 9
    case CUDNN_TYPE_TENSOR_REORDERING_MODE: case CUDNN_TYPE_RESAMPLE_MODE:
    case CUDNN_TYPE_PADDING_MODE: case CUDNN_TYPE_INT32: case CUDNN_TYPE_SIGNAL_MODE:
    case CUDNN_TYPE_NORM_MODE: case CUDNN_TYPE_NORM_FWD_PHASE: case CUDNN_TYPE_RNG_DISTRIBUTION:
#endif
        return sizeof(int32_t);
#if CUDNN_MAJOR >= 9
    case CUDNN_TYPE_CHAR: return sizeof(char);
    case CUDNN_TYPE_FRACTION: return sizeof(cudnnFraction_t);
#endif
    default: return 0;
    }
}

static inline int remu_backend_device_pointer_attr(cudnnBackendAttributeName_t name)
{
    switch (name) {
    case CUDNN_ATTR_VARIANT_PACK_DATA_POINTERS:
    case CUDNN_ATTR_VARIANT_PACK_WORKSPACE:
    case CUDNN_ATTR_VARIANT_PACK_INTERMEDIATES:
        return 1;
    default: return 0;
    }
}
#endif
