<script setup lang="ts">
import { nextTick, ref } from 'vue'

type TabId = 'yaml' | 'terminal'

const activeTab = ref<TabId>('yaml')
const yamlTabRef = ref<HTMLButtonElement | null>(null)
const terminalTabRef = ref<HTMLButtonElement | null>(null)

function selectTab(tab: TabId, moveFocus = false) {
  activeTab.value = tab
  if (moveFocus) {
    nextTick(() => {
      ;(tab === 'yaml' ? yamlTabRef.value : terminalTabRef.value)?.focus()
    })
  }
}

function onTabKeydown(event: KeyboardEvent) {
  if (event.key === 'ArrowRight' || event.key === 'ArrowLeft') {
    event.preventDefault()
    selectTab(activeTab.value === 'yaml' ? 'terminal' : 'yaml', true)
  } else if (event.key === 'Home') {
    event.preventDefault()
    selectTab('yaml', true)
  } else if (event.key === 'End') {
    event.preventDefault()
    selectTab('terminal', true)
  }
}
</script>

<template>
  <div class="hero-card">
    <div class="hero-card-header">
      <div class="hero-dots" aria-hidden="true">
        <span class="dot dot-red" />
        <span class="dot dot-yellow" />
        <span class="dot dot-green" />
      </div>
      <div class="hero-tabs" role="tablist" aria-label="scpm quick look">
        <button
          id="hero-tab-yaml"
          ref="yamlTabRef"
          type="button"
          role="tab"
          aria-controls="hero-panel-yaml"
          :aria-selected="activeTab === 'yaml'"
          :tabindex="activeTab === 'yaml' ? 0 : -1"
          :class="['hero-tab', { active: activeTab === 'yaml' }]"
          @click="selectTab('yaml')"
          @keydown="onTabKeydown"
        >
          scpm.yaml
        </button>
        <button
          id="hero-tab-terminal"
          ref="terminalTabRef"
          type="button"
          role="tab"
          aria-controls="hero-panel-terminal"
          :aria-selected="activeTab === 'terminal'"
          :tabindex="activeTab === 'terminal' ? 0 : -1"
          :class="['hero-tab', { active: activeTab === 'terminal' }]"
          @click="selectTab('terminal')"
          @keydown="onTabKeydown"
        >
          terminal
        </button>
      </div>
    </div>

    <div
      v-if="activeTab === 'yaml'"
      id="hero-panel-yaml"
      role="tabpanel"
      aria-labelledby="hero-tab-yaml"
      tabindex="0"
      class="hero-card-body"
    >
      <pre><code><span class="key">scala</span>: <span class="str">3.9.0</span>
<span class="key">mainClass</span>: <span class="str">hello.Main</span>

<span class="key">dependencies</span>:
  <span class="key">org.typelevel::cats-core</span>: <span class="str">2.13.0</span>

<span class="key">testDependencies</span>:
  <span class="key">org.scalameta::munit</span>: <span class="str">1.2.1</span></code></pre>
    </div>

    <div
      v-else
      id="hero-panel-terminal"
      role="tabpanel"
      aria-labelledby="hero-tab-terminal"
      tabindex="0"
      class="hero-card-body"
    >
      <pre><code><span class="cmd">$ scpm init hello &amp;&amp; cd hello</span>
<span class="muted">created scpm.yaml, src/main/scala/Main.scala, src/test/scala/MainSuite.scala</span>

<span class="cmd">$ scpm run -- you</span>
<span class="ok">locked</span> <span class="muted">5 systems → scpm-lock.yaml</span>
<span class="ok">compiled</span> <span class="muted">hello@jvm-3 in 0.9s</span>
Hello, you!

<span class="cmd">$ scpm test</span>
<span class="ok">passed</span> <span class="muted">hello@jvm-3: 1 test</span></code></pre>
    </div>
  </div>
</template>

<style scoped>
.hero-card {
  width: 100%;
  max-width: 520px;
  border-radius: 12px;
  border: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-alt);
  box-shadow: 0 20px 48px rgba(0, 0, 0, 0.22);
  overflow: hidden;
  text-align: left;
}

.hero-card-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 10px 14px;
  border-bottom: 1px solid var(--vp-c-divider);
  background: var(--vp-c-bg-soft);
}

.hero-dots {
  display: flex;
  gap: 6px;
}

.dot {
  width: 10px;
  height: 10px;
  border-radius: 50%;
  opacity: 0.75;
}

.dot-red { background: #ef4444; }
.dot-yellow { background: #f59e0b; }
.dot-green { background: #10b981; }

.hero-tabs {
  display: flex;
  gap: 6px;
}

.hero-tab {
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  padding: 3px 10px;
  border-radius: 6px;
  color: var(--vp-c-text-2);
  background: transparent;
  cursor: pointer;
  border: 1px solid transparent;
  transition: color 0.15s ease, background-color 0.15s ease, border-color 0.15s ease;
}

.hero-tab:hover {
  color: var(--vp-c-text-1);
}

.hero-tab.active {
  color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-soft);
  border-color: rgba(240, 100, 73, 0.35);
}

.hero-card-body {
  padding: 16px 18px;
  overflow-x: auto;
}

.hero-card-body pre {
  margin: 0;
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  line-height: 1.55;
  color: var(--vp-c-text-1);
}

.cmd { color: var(--vp-c-text-1); font-weight: 600; }
.muted { color: var(--vp-c-text-2); }
.ok { color: #10b981; font-weight: 600; }
.key { color: var(--vp-c-brand-1); }
.str { color: #d97706; }
.dark .str { color: #fbbf24; }
.bool { color: #2563eb; }
.dark .bool { color: #60a5fa; }
</style>
