/** Vue 3 控制台前端入口：挂载根组件并加载全局主题样式。 */
import { createApp } from 'vue'
import './style.css'
import App from './App.vue'

createApp(App).mount('#app')
