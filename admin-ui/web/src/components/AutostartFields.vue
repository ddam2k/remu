<script setup>
const startup = defineModel({ type: Object, required: true })

function toggle() {
  if (!startup.value.enabled) {
    startup.value.restart_on_failure = false
    return
  }
  if (!startup.value.entrypoint.length && !startup.value.command.length) {
    startup.value.command.push('')
  }
}
</script>

<template>
  <label><input v-model="startup.enabled" type="checkbox" @change="toggle"> 부팅 후 프로그램 자동 실행</label>
  <label v-if="startup.enabled">
    <input v-model="startup.restart_on_failure" type="checkbox"> 비정상 종료 시 5초 뒤 다시 실행
  </label>
  <p v-if="startup.enabled && !startup.restart_on_failure" class="muted">프로그램이 종료되면 VM도 종료됩니다.</p>
  <p v-if="startup.container" class="muted">이미지의 ENTRYPOINT와 CMD를 순서대로 실행합니다. 각 항목은 실행 파일 또는 인수 하나입니다. 가져온 이전 이미지에서 합쳐진 실행 명령은 CMD에 표시됩니다.</p>
  <p v-else class="muted">Linux 게스트에서 부팅 후 root로 실행됩니다. 각 항목에 실행 파일 또는 인수 하나를 입력하세요. 기존 VM에서 서비스가 자동 설치되지 않으면 아래 설치 명령을 한 번 실행하세요.</p>
  <div v-if="startup.container" class="startup-list">
    <strong>ENTRYPOINT</strong>
    <div v-for="(_, index) in startup.entrypoint" :key="index" class="startup-arg">
      <label>{{ index === 0 ? '실행 파일' : `인수 ${index}` }}<textarea v-model="startup.entrypoint[index]" rows="1" spellcheck="false" autocomplete="off"></textarea></label>
      <button class="button small" type="button" :aria-label="`ENTRYPOINT ${index + 1} 삭제`" @click="startup.entrypoint.splice(index, 1)">삭제</button>
    </div>
    <button class="button small" type="button" @click="startup.entrypoint.push('')">+ ENTRYPOINT 항목</button>
  </div>
  <div class="startup-list">
    <strong>{{ startup.container ? 'CMD' : '실행 명령' }}</strong>
    <div v-for="(_, index) in startup.command" :key="index" class="startup-arg">
      <label>{{ index === 0 && !startup.entrypoint.length ? '실행 파일' : `인수 ${index + (startup.entrypoint.length ? 1 : 0)}` }}<textarea v-model="startup.command[index]" rows="1" spellcheck="false" autocomplete="off" :placeholder="index === 0 && !startup.entrypoint.length ? '/usr/bin/my-program' : ''"></textarea></label>
      <button class="button small" type="button" :aria-label="`실행 명령 ${index + 1} 삭제`" @click="startup.command.splice(index, 1)">삭제</button>
    </div>
    <button class="button small" type="button" @click="startup.command.push('')">+ {{ startup.command.length || startup.entrypoint.length ? '인수' : '실행 파일' }} 추가</button>
  </div>
  <details v-if="!startup.container && startup.enabled" class="startup-list">
    <summary>기존 Linux VM의 게스트 서비스 설치</summary>
    <p class="muted">자동 실행 설정을 저장하고 VM을 시작한 뒤 게스트에서 root로 실행하세요. systemd 또는 OpenRC를 지원합니다.</p>
    <pre>mkdir -p /mnt/remu-seed
mount -o ro /dev/sr1 /mnt/remu-seed
sh /mnt/remu-seed/remu-install.sh
umount /mnt/remu-seed</pre>
    <p class="muted">별도 Seed 이미지를 연결한 VM에서는 qemu_fw_cfg 드라이버와 펌웨어 설치 스크립트를 사용할 수 있습니다.</p>
    <pre>modprobe qemu_fw_cfg
sh /sys/firmware/qemu_fw_cfg/by_name/opt/remu/autostart-install.sh/raw</pre>
  </details>
</template>

<style scoped>
.startup-list { margin-top: 16px; }
.startup-list > strong { display: block; margin-bottom: 6px; }
.startup-arg { display: grid; grid-template-columns: minmax(0, 1fr) auto; align-items: end; gap: 8px; margin-bottom: 8px; }
.startup-arg label { margin: 0; }
.startup-arg textarea { display: block; }
pre { white-space: pre-wrap; overflow-wrap: anywhere; }
</style>
