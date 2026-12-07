import { invoke } from '@tauri-apps/api/core'

const result = document.querySelector('#result')
document.querySelector('#info').addEventListener('click', async () => {
  try {
    result.textContent = await invoke('project_info')
  } catch (error) {
    result.textContent = String(error)
  }
})
