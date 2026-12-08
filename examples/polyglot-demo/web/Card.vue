<template>
  <div class="card">{{ title }}</div>
</template>

<script setup lang="ts">
defineProps<{ title: string }>()
</script>

<style scoped>
.card { padding: 1rem; }
</style>
