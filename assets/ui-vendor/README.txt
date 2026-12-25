Budding 1.9.16 静态交付包
================================

这个目录就是使用方需要的全部前端资源，不需要 Node / pnpm。

接入步骤：
1. 把整个目录挂到静态路由（Spring Boot 的 META-INF/resources、Go 的 embed.FS、
   Rust 的 include_dir!、Nginx 或对象存储都可以）。
2. 页面里引入脚本，并显式调用一次 embed：

   <script src="/budding/budding.js"></script>
   <script>
     fetch('/api/pages/home')
       .then((r) => r.json())
       .then((schema) => BuddingSDK.embed('#root', schema))
   </script>

   budding.css 由脚本按自身目录自动引入，页面不用写 link。
3. 需要图表等按需能力时，在 embed 的 packs 选项里显式声明内置类型：

   BuddingSDK.embed('#root', schema, {
     packs: {
       echarts: {
         url: '/budding/packs/echarts.mjs',
         namespace: 'budding',
         types: ['chart']
       }
     }
   })

   其它官方 Pack 的 types 分别为 terminal / code / office / pdf，写法相同。
   第三方 vendor:type Pack 才能简写为 { acme: '/budding/packs/acme.mjs' }。
   也可以先 BuddingSDK.registerPack('echarts', '/budding/packs/echarts.mjs')
   再调用 embed；该写法会在 embed 时直接加载，不按类型懒加载。

4. 静态托管只使用默认 packs/<name>.mjs，不需要 import map。
   .external.mjs 保留 vue / @budding/kernel/renderer-sdk / prismjs 等裸模块导入，
   仅供具备打包器或完整 import map 的宿主；budding.js 是 IIFE，不能直接作为
   renderer-sdk 的 import map 目标，零构建页面不要使用 .external.mjs。

可选图标子集（budding-icons.css / .woff2）：
- 内建子集覆盖组件自用图标 + 常用菜单图标；Schema 里用到子集之外的 mdi 图标需自行生成。
- 用本服务在线构建器（/icons）点选累积成一款子集并下载，产物即同名 css + woff2 + json。
- 用法：<link rel="stylesheet" href="/budding/budding-icons.css" />

版本：1.9.16
