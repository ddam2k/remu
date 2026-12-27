<script setup>
import { computed } from 'vue'

const props = defineProps({
  modelValue: { type: Array, default: () => [] },
  devices: { type: Array, default: () => [] },
  node: String,
  dxgAvailable: Boolean,
  dxgProxy: Boolean,
  cudaProxy: Boolean,
  cudaDevices: { type: Array, default: () => [] },
  dxgVramMaxMib: { type: Number, default: 0 },
  dxgVramFixedMib: { type: Number, default: 0 },
})
const emit = defineEmits(['update:modelValue', 'update:dxgProxy', 'update:dxgVramMaxMib', 'update:dxgVramFixedMib'])
const choices = computed(() => [
  ...props.devices,
  ...props.modelValue.filter(address => !props.devices.some(device => device.address === address))
    .map(address => ({ address, available: false, reason: '현재 노드에서 감지되지 않음' })),
])
function selectable(device) {
  return props.modelValue.includes(device.address) || (!props.dxgProxy && device.available && props.modelValue.length < 8 &&
    !props.devices.some(other => other.address !== device.address && other.iommu_group === device.iommu_group &&
      props.modelValue.includes(other.address)))
}
function toggle(device, checked) {
  emit('update:modelValue', checked ? [...props.modelValue, device.address] : props.modelValue.filter(address => address !== device.address))
}
</script>

<template>
  <div>
    <h3>{{dxgAvailable || dxgProxy ? 'GPU 할당' : '물리 GPU 할당'}}</h3>
    <p v-if="!node" class="muted">배치 노드를 먼저 선택하세요.</p>
    <p v-else-if="!choices.length && !dxgAvailable && !dxgProxy" class="muted">이 노드에서 할당할 수 있는 GPU가 없습니다.</p>
    <div v-else-if="choices.length" class="checks">
      <label v-for="device in choices" :key="device.address">
        <input type="checkbox" :checked="modelValue.includes(device.address)" :disabled="!selectable(device)"
          @change="toggle(device, $event.target.checked)">
        <span>{{device.address}} <span v-if="device.vendor">({{device.vendor}}:{{device.device}})</span>
          <small v-if="device.iommu_group">IOMMU 그룹 {{device.iommu_group}}</small>
          <small v-if="!device.available">{{device.reason}}</small>
        </span>
      </label>
    </div>
    <p v-if="modelValue.length" class="muted">GPU는 VM이 실행되는 동안 전용으로 사용됩니다. 메모리 스냅샷과 빈 페이지 회수는 사용할 수 없습니다.</p>
    <div v-if="dxgAvailable || dxgProxy" class="checks">
      <label>
        <input type="checkbox" :checked="dxgProxy" :disabled="!dxgProxy && (!dxgAvailable || modelValue.length > 0)"
          @change="emit('update:dxgProxy', $event.target.checked)">
        {{cudaProxy?'CUDA GPU 프록시':'WSL GPU-P (실험적 DXG 프록시)'}}
        <span v-if="cudaProxy && cudaDevices.length"> · {{cudaDevices.map(gpu => gpu.name).join(', ')}}</span>
      </label>
    </div>
    <p v-if="dxgProxy&&cudaProxy" class="muted">CUDA GPU 프록시를 사용하려면 게스트에 REMu GPU 드라이버와 CUDA 호환 라이브러리가 필요합니다.</p>
    <template v-if="dxgProxy&&!cudaProxy">
      <div class="field-grid">
        <label>최대 GPU VRAM (MiB)<input type="number" min="0" max="4294967295" step="1" :value="dxgVramMaxMib" @input="emit('update:dxgVramMaxMib', Number($event.target.value))"><small>0이면 고정 예약량 또는 제한 없음을 적용합니다.</small></label>
        <label>고정 GPU VRAM (MiB)<input type="number" min="0" max="4294967295" step="1" :value="dxgVramFixedMib" @input="emit('update:dxgVramFixedMib', Number($event.target.value))"><small>게스트의 GPU 장치 생성 시 Windows에 요청할 전용 메모리 예약량입니다. 0이면 예약 없음.</small></label>
      </div>
      <p v-if="dxgVramMaxMib && dxgVramFixedMib > dxgVramMaxMib" class="error">고정 GPU VRAM은 최대 GPU VRAM을 초과할 수 없습니다.</p>
      <p class="muted">Linux 게스트에 REMu DXG 드라이버와 호스트에 맞는 WSL용 GPU 라이브러리가 필요합니다. 예약 및 메모리 배치는 Windows WDDM 정책에 따릅니다.</p>
    </template>
  </div>
</template>
