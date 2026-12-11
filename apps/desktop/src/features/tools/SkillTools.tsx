import { useState, type FormEvent } from "react";
import { Button, Field, Panel } from "../../components/ui";
import type { RunTool, ToolsSnapshot } from "./api";

export function SkillTools({ snapshot, busy, run }: { snapshot: ToolsSnapshot; busy: boolean; run: RunTool }) {
  const [url, setUrl] = useState("");
  const [branch, setBranch] = useState("");
  const [host, setHost] = useState("");
  const [token, setToken] = useState("");
  const [query, setQuery] = useState("");
  function addRepository(event: FormEvent): void {
    event.preventDefault();
    void run({ kind: "repositoryAdd", url: url.trim(), branch: branch.trim() || null });
  }
  async function saveToken(event: FormEvent): Promise<void> {
    event.preventDefault();
    await run({ kind: "hostToken", host: host.trim(), token });
    setToken("");
  }
  function removeSkill(name: string): void {
    if (window.confirm(`卸载 ${name}？本地修改会被检测并阻止删除。`)) void run({ kind: "skillRemove", name });
  }
  function removeRepository(id: string): void {
    if (window.confirm("移除仓库缓存？已安装的 Skills 将保留。")) void run({ kind: "repositoryRemove", id });
  }
  return <>
    <Panel title="已安装 Skills">
      <p>显示当前 Codex 目录和用户共享目录的 Skills。新安装写入当前 Codex 的 skills 文件夹；外部安装和本地修改会保留。</p>
      {snapshot.skills.length === 0 && <p>当前目录没有 Skills。</p>}
      <ul className="tools-list">{snapshot.skills.map((skill) => <li key={skill.path}>
        <h3>{skill.name}</h3><p>{skill.description}</p><p>{skill.managed ? "Companion 管理" : "外部安装，保留原文件"}{skill.modified && " · 有本地修改"}</p>
        <div className="tools-actions"><Button disabled={busy || !skill.managed || skill.modified} onClick={() => void run({ kind: "skillUpdate", name: skill.name })}>更新</Button><Button disabled={busy || !skill.managed || skill.modified} variant="danger" onClick={() => removeSkill(skill.name)}>卸载</Button></div>
      </li>)}</ul>
    </Panel>
    <Panel title="Skills 仓库与发现">
      <form className="tools-form" onSubmit={addRepository}>
        <Field label="Git 仓库（必填）"><input required disabled={busy} value={url} onChange={(event) => setUrl(event.target.value)} aria-describedby="skill-repository-help" /></Field>
        <p id="skill-repository-help">支持 GitHub、GitLab、Gitea、Forgejo 与私有 HTTPS Git 主机；GitHub 也可填写 owner/repo。</p>
        <Field label="分支（留空使用默认分支）"><input disabled={busy} value={branch} onChange={(event) => setBranch(event.target.value)} /></Field>
        <Button type="submit" disabled={busy || !url.trim()}>添加并发现 Skills</Button>
      </form>
      <Field label="搜索 Skills"><input type="search" value={query} onChange={(event) => setQuery(event.target.value)} /></Field>
      {snapshot.repositories.map((repository) => {
        const skills = repository.skills.filter((skill) => `${skill.name} ${skill.description}`.toLocaleLowerCase().includes(query.toLocaleLowerCase()));
        return <section className="tools-repository" key={repository.id} aria-label={repository.url}>
          <h3>{repository.url}</h3><p>{repository.branch ?? "默认分支"}</p>
          <div className="tools-actions"><Button disabled={busy} onClick={() => void run({ kind: "repositoryRefresh", id: repository.id })}>刷新仓库</Button><Button disabled={busy} variant="danger" onClick={() => removeRepository(repository.id)}>移除仓库</Button></div>
          <ul className="tools-list">{skills.map((skill) => {
            const installed = snapshot.skills.some((entry) => entry.name === skill.name);
            return <li key={skill.path}><h4>{skill.name}</h4><p>{skill.description}</p><code>{skill.path}</code><Button disabled={busy || installed} onClick={() => void run({ kind: "skillInstall", repository: repository.id, path: skill.path })}>{installed ? "同名 Skill 已安装" : "安装"}</Button></li>;
          })}</ul>
          {skills.length === 0 && <p>没有匹配的 SKILL.md。</p>}
        </section>;
      })}
    </Panel>
    <Panel title="私有仓库访问令牌">
      <p>令牌仅保存在本机私有文件，保存后不回显；只发送给配置的 HTTPS 主机。</p>
      <form onSubmit={(event) => void saveToken(event)} className="tools-form">
        <Field label="主机名（必填）"><input required disabled={busy} value={host} onChange={(event) => setHost(event.target.value)} placeholder="gitlab.example.com" autoComplete="off" /></Field>
        <Field label="访问令牌（必填）"><input required disabled={busy} type="password" autoComplete="new-password" value={token} onChange={(event) => setToken(event.target.value)} /></Field>
        <Button type="submit" disabled={busy || !host.trim() || !token}>保存令牌</Button>
      </form>
      <ul className="tools-list">{snapshot.tokenHosts.map((name) => <li key={name}><span>{name} · 已保存</span><Button disabled={busy} variant="danger" onClick={() => void run({ kind: "hostToken", host: name, token: null })}>移除令牌</Button></li>)}</ul>
    </Panel>
  </>;
}
