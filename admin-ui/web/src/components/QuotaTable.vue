<script setup>
const props=defineProps({quota:Object,requested:Object})
const fields=[['cpus','vCPU',1],['memory_mib','메모리 (GiB)',1024],['disk_bytes','디스크 (GiB)',2**30],['vms','VM 대수',1]]
const format=(value,scale)=>value==null?'무제한':Number((value/scale).toFixed(3)).toLocaleString('ko-KR')
</script>
<template>
  <div v-if="quota" class="table-scroll">
    <table>
      <thead><tr><th>항목</th><th>한도</th><th>할당</th><th>예약</th><th>잔여</th><th v-if="requested">예상 증가</th></tr></thead>
      <tbody><tr v-for="[key,label,scale] in fields" :key="key">
        <td>{{label}}</td><td>{{format(quota[key].limit,scale)}}</td><td>{{format(quota[key].allocated,scale)}}</td><td>{{format(quota[key].reserved,scale)}}</td><td>{{format(quota[key].available,scale)}}</td>
        <td v-if="requested" :class="quota[key].available!==null&&requested[key]>quota[key].available?'error':''">{{requested[key]==null?'확인 후 결정':format(requested[key],scale)}}</td>
      </tr></tbody>
    </table>
  </div>
</template>
