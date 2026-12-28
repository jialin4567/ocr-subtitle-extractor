import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../ipc/commands", () => ({
  analyzeRegionStyleRule: vi.fn(),
}));

import { analyzeRegionStyleRule } from "../../ipc/commands";
import type {
  AnalyzeRegionStyleRuleResult,
  RoiDto,
} from "../../ipc/types";
import {
  RegionStyleRulePanel,
  type RegionStyleRulePanelProps,
} from "./RegionStyleRulePanel";

const ROI: RoiDto = { x: 0.1, y: 0.2, w: 0.6, h: 0.12 };
const MAX_BYTES = 2 * 1024 * 1024;

let fileSeq = 0;

function makeProps(
  overrides: Partial<RegionStyleRulePanelProps> = {},
): RegionStyleRulePanelProps {
  return {
    regionId: "region-1",
    styleRule: undefined,
    roi: ROI,
    disabled: false,
    videoPath: "/videos/movie.mkv",
    previewTimeSec: 12.345,
    onChangeStyleRule: vi.fn(),
    ...overrides,
  };
}

function renderPanel(overrides: Partial<RegionStyleRulePanelProps> = {}) {
  const props = makeProps(overrides);
  const view = render(<RegionStyleRulePanel {...props} />);
  return { props, ...view };
}

function expandPanel() {
  fireEvent.click(
    screen.getByRole("button", { name: "视觉样式筛选（可选）" }),
  );
}

function imageFile(
  name = "sample.png",
  type = "image/png",
  size?: number,
): File {
  fileSeq += 1;
  if (size !== undefined) {
    return new File([new Uint8Array(size)], name, { type });
  }
  return new File([new Uint8Array([fileSeq, 1, 2, 3])], name, { type });
}

function selectFiles(input: HTMLElement, files: File[]) {
  Object.defineProperty(input, "files", {
    configurable: true,
    value: files,
  });
  fireEvent.change(input);
}

async function addSamplesViaInput(
  inputLabel: "添加主样本图片" | "添加对比样本图片",
  files: File[],
  kind: "主样本" | "对比样本",
  expectedCount: number,
) {
  selectFiles(screen.getByLabelText(inputLabel), files);
  await waitFor(() => {
    expect(
      screen.queryAllByAltText(new RegExp(`^${kind} \\d+ 预览$`)),
    ).toHaveLength(expectedCount);
  });
}

function makeResult(
  patch: Partial<AnalyzeRegionStyleRuleResult> = {},
): AnalyzeRegionStyleRuleResult {
  return {
    usable: true,
    visualTraits: "倾斜连笔的手写艺术花体",
    contrastTraits: "端正规整的无衬线印刷体",
    warning: "",
    styleRule: "排除花体规则",
    excludeStyleRule: "排除花体规则",
    keepStyleRule: "保留花体规则",
    autoApply: true,
    model: "test-vision-model",
    elapsedMs: 120,
    ...patch,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

class ControlledFileReader {
  static instances: ControlledFileReader[] = [];
  result: string | null = null;
  error: DOMException | null = null;
  onload: (() => void) | null = null;
  onerror: (() => void) | null = null;
  private file: File | null = null;

  constructor() {
    ControlledFileReader.instances.push(this);
  }

  readAsDataURL(file: Blob) {
    this.file = file as File;
  }

  finish() {
    const file = this.file;
    this.result = `data:${file?.type ?? "image/png"};base64,${encodeURIComponent(
      file?.name ?? "sample",
    )}`;
    this.onload?.();
  }

  fail(message = "读取失败") {
    this.error = new DOMException(message, "NotReadableError");
    this.onerror?.();
  }
}

function stubControlledFileReader() {
  ControlledFileReader.instances = [];
  vi.stubGlobal(
    "FileReader",
    ControlledFileReader as unknown as typeof FileReader,
  );
}

beforeEach(() => {
  vi.mocked(analyzeRegionStyleRule).mockReset();
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  vi.unstubAllGlobals();
});

describe("RegionStyleRulePanel 折叠入口与手动规则编辑", () => {
  it("默认折叠；已有非空 styleRule 时显示已设规则徽标，展开后实时计数与校验并支持一键清空", () => {
    const { props } = renderPanel({ styleRule: "旧规则" });

    const toggle = screen.getByRole("button", {
      name: "视觉样式筛选（可选）",
    });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.getByText("已设规则")).toBeInTheDocument();
    expect(
      screen.queryByLabelText("视觉样式筛选规则"),
    ).not.toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    const textarea = screen.getByLabelText("视觉样式筛选规则");
    expect(textarea).toHaveValue("旧规则");
    expect(screen.getByText("3 / 500")).toBeInTheDocument();
    expect(
      screen.getByText("建议只截取目标文字及少量上下文"),
    ).toBeInTheDocument();

    fireEvent.change(textarea, { target: { value: "新规则二" } });
    expect(props.onChangeStyleRule).toHaveBeenLastCalledWith(
      "region-1",
      "新规则二",
    );
    expect(screen.getByText("4 / 500")).toBeInTheDocument();

    fireEvent.change(textarea, { target: { value: "坏\u0000字符" } });
    expect(screen.getByText(/非法控制字符/)).toBeInTheDocument();
    expect(props.onChangeStyleRule).toHaveBeenLastCalledWith(
      "region-1",
      "坏\u0000字符",
    );

    const tooLong = "a".repeat(501);
    fireEvent.change(textarea, { target: { value: tooLong } });
    expect(screen.getByText(/过长/)).toBeInTheDocument();
    expect(screen.getByText("501 / 500")).toBeInTheDocument();

    fireEvent.change(textarea, { target: { value: "待清空" } });
    fireEvent.click(screen.getByRole("button", { name: "清空规则" }));
    expect(props.onChangeStyleRule).toHaveBeenLastCalledWith(
      "region-1",
      undefined,
    );
    expect(textarea).toHaveValue("");
    expect(screen.getByText("0 / 500")).toBeInTheDocument();
  });

  it("无规则时默认折叠不显示徽标，空规则清空按钮禁用", () => {
    renderPanel();
    expect(screen.queryByText("已设规则")).not.toBeInTheDocument();
    expect(
      screen.queryByLabelText("视觉样式筛选规则"),
    ).not.toBeInTheDocument();
    expandPanel();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("");
    expect(screen.getByRole("button", { name: "清空规则" })).toBeDisabled();
  });

  it("展开后提供显式「收起」按钮与滚动高度上限，点击可立即折叠面板", () => {
    renderPanel();
    expect(
      screen.queryByRole("button", { name: "收起" }),
    ).not.toBeInTheDocument();
    expandPanel();
    const toggle = screen.getByRole("button", {
      name: "视觉样式筛选（可选）",
    });
    const panel = screen.getByRole("region", {
      name: "视觉样式筛选面板",
    });
    expect(panel.style.overflowY).toBe("auto");
    expect(panel.style.maxHeight).toContain("260px");

    const collapse = screen.getByRole("button", { name: "收起" });
    fireEvent.click(collapse);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(
      screen.queryByRole("region", { name: "视觉样式筛选面板" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "收起" }),
    ).not.toBeInTheDocument();
  });
});

describe("RegionStyleRulePanel 样本管理与校验", () => {
  it("支持文件添加主/对比样本、缩略图预览与删除，并拦截非法格式、超 2MB 与数量上限", async () => {
    renderPanel();
    expandPanel();

    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main-1.png")],
      "主样本",
      1,
    );
    expect(screen.getByText("主样本（1 / 3）")).toBeInTheDocument();

    selectFiles(screen.getByLabelText("添加主样本图片"), [
      imageFile("bad.gif", "image/gif"),
    ]);
    await waitFor(() => {
      expect(
        screen.getByText(/仅支持 JPEG \/ PNG \/ WebP 图片/),
      ).toBeInTheDocument();
    });
    expect(
      screen.getAllByAltText(/^主样本 \d+ 预览$/),
    ).toHaveLength(1);

    selectFiles(screen.getByLabelText("添加主样本图片"), [
      imageFile("big.png", "image/png", MAX_BYTES + 1),
    ]);
    await waitFor(() => {
      expect(screen.getByText(/不能超过 2MB/)).toBeInTheDocument();
    });
    expect(
      screen.getAllByAltText(/^主样本 \d+ 预览$/),
    ).toHaveLength(1);

    await addSamplesViaInput(
      "添加主样本图片",
      [
        imageFile("main-2.jpg", "image/jpeg"),
        imageFile("main-3.webp", "image/webp"),
        imageFile("main-4.png"),
      ],
      "主样本",
      3,
    );
    expect(screen.getByText(/主样本图最多 3 张/)).toBeInTheDocument();
    expect(screen.getByText("主样本（3 / 3）")).toBeInTheDocument();

    selectFiles(screen.getByLabelText("添加主样本图片"), [
      imageFile("main-5.png"),
    ]);
    await waitFor(() => {
      expect(screen.getByText(/主样本图最多 3 张/)).toBeInTheDocument();
    });
    expect(
      screen.getAllByAltText(/^主样本 \d+ 预览$/),
    ).toHaveLength(3);

    fireEvent.click(screen.getByRole("button", { name: "删除主样本 2" }));
    expect(
      screen.getAllByAltText(/^主样本 \d+ 预览$/),
    ).toHaveLength(2);
    expect(screen.getByText("主样本（2 / 3）")).toBeInTheDocument();

    await addSamplesViaInput(
      "添加对比样本图片",
      [
        imageFile("contrast-1.png"),
        imageFile("contrast-2.png"),
        imageFile("contrast-3.png"),
      ],
      "对比样本",
      2,
    );
    expect(screen.getByText(/对比样本图最多 2 张/)).toBeInTheDocument();
    expect(screen.getByText("对比样本（2 / 2）")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "删除对比样本 1" }));
    expect(
      screen.getAllByAltText(/^对比样本 \d+ 预览$/),
    ).toHaveLength(1);
    expect(screen.getByText("对比样本（1 / 2）")).toBeInTheDocument();
  });

  it("支持粘贴与拖入添加主样本和对比样本", async () => {
    renderPanel();
    expandPanel();
    const panel = screen.getByRole("region", {
      name: "视觉样式筛选面板",
    });
    const contrastZone = screen.getByRole("group", {
      name: "对比样本区域",
    });

    fireEvent.paste(panel, {
      clipboardData: { files: [imageFile("paste-main.png")], items: [] },
    });
    await waitFor(() => {
      expect(
        screen.getAllByAltText(/^主样本 \d+ 预览$/),
      ).toHaveLength(1);
    });

    fireEvent.drop(panel, {
      dataTransfer: { files: [imageFile("drop-main.png")] },
    });
    await waitFor(() => {
      expect(
        screen.getAllByAltText(/^主样本 \d+ 预览$/),
      ).toHaveLength(2);
    });

    fireEvent.drop(contrastZone, {
      dataTransfer: { files: [imageFile("drop-contrast.png")] },
    });
    await waitFor(() => {
      expect(
        screen.getAllByAltText(/^对比样本 \d+ 预览$/),
      ).toHaveLength(1);
    });

    fireEvent.paste(contrastZone, {
      clipboardData: { files: [imageFile("paste-contrast.png")], items: [] },
    });
    await waitFor(() => {
      expect(
        screen.getAllByAltText(/^对比样本 \d+ 预览$/),
      ).toHaveLength(2);
    });
    expect(
      screen.getAllByAltText(/^主样本 \d+ 预览$/),
    ).toHaveLength(2);
  });

  it("采样当前帧开关计入主样本 1~3 上限；无有效视频路径时禁用", async () => {
    const { rerender } = renderPanel({ videoPath: undefined });
    expandPanel();
    const checkbox = screen.getByRole("checkbox", {
      name: "采样当前视频帧（按当前框裁剪）",
    });
    expect(checkbox).toBeDisabled();
    expect(
      screen.getByText(/需要有效的视频路径、预览时间与区域框/),
    ).toBeInTheDocument();

    rerender(
      <RegionStyleRulePanel
        {...makeProps({ videoPath: "/videos/movie.mkv", previewTimeSec: 5 })}
      />,
    );
    const enabledCheckbox = screen.getByRole("checkbox", {
      name: "采样当前视频帧（按当前框裁剪）",
    });
    expect(enabledCheckbox).toBeEnabled();

    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png"), imageFile("m2.png"), imageFile("m3.png")],
      "主样本",
      3,
    );
    fireEvent.click(enabledCheckbox);
    expect(enabledCheckbox).not.toBeChecked();
    expect(screen.getByText(/主样本图最多 3 张（含当前帧/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "删除主样本 1" }));
    fireEvent.click(enabledCheckbox);
    expect(enabledCheckbox).toBeChecked();
    expect(screen.getByText("主样本（3 / 3）")).toBeInTheDocument();
  });
});

describe("RegionStyleRulePanel 分析调用与结果处理", () => {
  it("未勾选当前帧时不传 path/timestampSec/roi，自动套用规则并展示请求载荷", async () => {
    const result = makeResult();
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(result);
    const { props } = renderPanel();
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main.png")],
      "主样本",
      1,
    );
    await addSamplesViaInput(
      "添加对比样本图片",
      [imageFile("contrast.png")],
      "对比样本",
      1,
    );

    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    });

    const request = vi.mocked(analyzeRegionStyleRule).mock.calls[0][0];
    expect(request.intent).toBe("exclude_matching");
    expect(request.sampleImages).toHaveLength(1);
    expect(request.sampleImages?.[0]).toMatch(/^data:image\/png;base64,/);
    expect(request.contrastImages).toHaveLength(1);
    expect(request.contrastImages?.[0]).toMatch(/^data:image\/png;base64,/);
    expect(request).not.toHaveProperty("captureCurrentFrame");
    expect(request).not.toHaveProperty("path");
    expect(request).not.toHaveProperty("timestampSec");
    expect(request).not.toHaveProperty("roi");

    await waitFor(() => {
      expect(
        screen.getByText("已根据样本分析自动套用规则"),
      ).toBeInTheDocument();
    });
    expect(props.onChangeStyleRule).toHaveBeenCalledWith(
      "region-1",
      "排除花体规则",
    );
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue(
      "排除花体规则",
    );
    expect(screen.getByText("已设规则")).toBeInTheDocument();
  });

  it("勾选采样当前帧时传入 captureCurrentFrame=true 与 path/timestampSec/roi", async () => {
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({ keepStyleRule: "保留花体规则" }),
    );
    renderPanel({
      videoPath: "/videos/demo.mkv",
      previewTimeSec: 23.456,
      roi: ROI,
    });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main.png")],
      "主样本",
      1,
    );
    fireEvent.click(
      screen.getByRole("checkbox", {
        name: "采样当前视频帧（按当前框裁剪）",
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));

    await waitFor(() => {
      expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    });
    expect(vi.mocked(analyzeRegionStyleRule).mock.calls[0][0]).toEqual({
      intent: "keep_matching",
      sampleImages: [expect.stringMatching(/^data:image\/png;base64,/)],
      contrastImages: [],
      captureCurrentFrame: true,
      path: "/videos/demo.mkv",
      timestampSec: 23.456,
      roi: ROI,
    });
  });

  it("warning 非空不自动覆盖已有规则，展示候选预览并允许手动确认套用", async () => {
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        warning: "样本与对比图视觉不可区分，已取消自动套用",
        styleRule: "候选排除规则",
        excludeStyleRule: "候选排除规则",
        keepStyleRule: "候选保留规则",
        autoApply: false,
      }),
    );
    const { props } = renderPanel({ styleRule: "旧规则" });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main.png")],
      "主样本",
      1,
    );

    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(
        screen.getByText("样本与对比图视觉不可区分，已取消自动套用"),
      ).toBeInTheDocument();
    });
    expect(props.onChangeStyleRule).not.toHaveBeenCalled();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("旧规则");
    expect(screen.getByText("候选排除规则")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "仍要套用" }));
    expect(props.onChangeStyleRule).toHaveBeenCalledWith(
      "region-1",
      "候选排除规则",
    );
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue(
      "候选排除规则",
    );
    expect(
      screen.queryByRole("button", { name: "仍要套用" }),
    ).not.toBeInTheDocument();
  });

  it("usable=false 与请求抛错均不覆盖已有 styleRule，并展示明确错误提示", async () => {
    const { props } = renderPanel({ styleRule: "旧规则" });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main.png")],
      "主样本",
      1,
    );

    vi.mocked(analyzeRegionStyleRule).mockResolvedValueOnce(
      makeResult({
        usable: false,
        warning: "样本过于模糊，无法提炼特征",
        styleRule: undefined,
        excludeStyleRule: undefined,
        keepStyleRule: undefined,
        autoApply: false,
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(
        screen.getByText("样本过于模糊，无法提炼特征"),
      ).toBeInTheDocument();
    });
    expect(props.onChangeStyleRule).not.toHaveBeenCalled();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("旧规则");
    expect(
      screen.queryByRole("button", { name: "仍要套用" }),
    ).not.toBeInTheDocument();

    vi.mocked(analyzeRegionStyleRule).mockRejectedValueOnce({
      code: "network",
      message: "网络连接失败",
    });
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(
        screen.getByText("样式分析失败：网络连接失败"),
      ).toBeInTheDocument();
    });
    expect(props.onChangeStyleRule).not.toHaveBeenCalled();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("旧规则");
  });

  it("同一组样本切换 exclude_matching/keep_matching 命中缓存，仅调用 1 次分析并对称切换规则", async () => {
    const excludeRule = "忽略手写花体，保留印刷体字幕";
    const keepRule = "仅保留手写花体文字";
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        styleRule: excludeRule,
        excludeStyleRule: excludeRule,
        keepStyleRule: keepRule,
      }),
    );
    const { props } = renderPanel();
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main.png")],
      "主样本",
      1,
    );

    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(props.onChangeStyleRule).toHaveBeenCalledWith(
        "region-1",
        excludeRule,
      );
    });
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    expect(props.onChangeStyleRule).toHaveBeenLastCalledWith(
      "region-1",
      keepRule,
    );
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue(keepRule);

    fireEvent.click(screen.getByRole("button", { name: "排除这类样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    expect(props.onChangeStyleRule).toHaveBeenLastCalledWith(
      "region-1",
      excludeRule,
    );
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue(
      excludeRule,
    );
  });

  it("缓存命中但原结果有 warning 时仍不自动覆盖，仅更新对称候选预览待手动套用", async () => {
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        warning: "单张样本无法确认跨帧稳定",
        styleRule: "排除候选规则",
        excludeStyleRule: "排除候选规则",
        keepStyleRule: "保留候选规则",
        autoApply: false,
      }),
    );
    const { props } = renderPanel({ styleRule: "旧规则" });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main.png")],
      "主样本",
      1,
    );

    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(
        screen.getByText("单张样本无法确认跨帧稳定"),
      ).toBeInTheDocument();
    });
    expect(props.onChangeStyleRule).not.toHaveBeenCalled();
    expect(screen.getByText("排除候选规则")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    expect(props.onChangeStyleRule).not.toHaveBeenCalled();
    expect(
      screen.getByText("单张样本无法确认跨帧稳定"),
    ).toBeInTheDocument();
    expect(screen.getByText("保留候选规则")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "仍要套用" }));
    expect(props.onChangeStyleRule).toHaveBeenCalledWith(
      "region-1",
      "保留候选规则",
    );
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue(
      "保留候选规则",
    );
  });
});

describe("RegionStyleRulePanel 异步版本防覆盖与禁用态", () => {
  it("请求飞行中切换区域后，迟到响应被静默丢弃且不影响新区域", async () => {
    const pending = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule).mockReturnValueOnce(pending.promise);
    const onChange = vi.fn();
    const view = render(
      <RegionStyleRulePanel
        {...makeProps({ regionId: "region-1", onChangeStyleRule: onChange })}
      />,
    );
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);

    view.rerender(
      <RegionStyleRulePanel
        {...makeProps({
          regionId: "region-2",
          styleRule: "区域2旧规则",
          onChangeStyleRule: onChange,
        })}
      />,
    );
    expect(
      screen.queryByLabelText("视觉样式筛选规则"),
    ).not.toBeInTheDocument();

    await act(async () => {
      pending.resolve(makeResult({ styleRule: "迟到规则" }));
      await pending.promise;
    });

    expect(onChange).not.toHaveBeenCalled();
    expandPanel();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue(
      "区域2旧规则",
    );
  });

  it("请求飞行中修改样本后，迟到响应被静默丢弃", async () => {
    const pending = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule).mockReturnValueOnce(pending.promise);
    const { props } = renderPanel();
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);

    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m2.png")],
      "主样本",
      2,
    );

    await act(async () => {
      pending.resolve(makeResult({ styleRule: "迟到规则" }));
      await pending.promise;
    });

    expect(props.onChangeStyleRule).not.toHaveBeenCalled();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("");
    expect(
      screen.queryByText("已根据样本分析自动套用规则"),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "AI 分析样式" })).toBeEnabled();
  });

  it("请求飞行中手动编辑 styleRule 后，迟到响应被静默丢弃且不覆盖手改内容", async () => {
    const pending = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule).mockReturnValueOnce(pending.promise);
    const { props } = renderPanel({ styleRule: "旧规则" });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);

    const textarea = screen.getByLabelText("视觉样式筛选规则");
    fireEvent.change(textarea, { target: { value: "用户手改规则" } });
    expect(props.onChangeStyleRule).toHaveBeenLastCalledWith(
      "region-1",
      "用户手改规则",
    );
    vi.mocked(props.onChangeStyleRule).mockClear();

    await act(async () => {
      pending.resolve(makeResult({ styleRule: "迟到规则" }));
      await pending.promise;
    });

    expect(props.onChangeStyleRule).not.toHaveBeenCalled();
    expect(textarea).toHaveValue("用户手改规则");
    expect(
      screen.queryByText("已根据样本分析自动套用规则"),
    ).not.toBeInTheDocument();
  });

  it("仅识别这类样式常驻展示白名单漏识提示，切回排除后隐藏", () => {
    renderPanel();
    expandPanel();
    const hint = /换歌\/新样式\/双语异字体可能漏识，可补充代表样本或微调规则/;
    expect(screen.queryByText(hint)).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    expect(screen.getByText(hint)).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "仅识别这类样式" }),
    ).toHaveAttribute("aria-pressed", "true");

    fireEvent.click(screen.getByRole("button", { name: "排除这类样式" }));
    expect(screen.queryByText(hint)).not.toBeInTheDocument();
  });

  it("disabled=true 时输入、样本增删与分析按钮全部禁用", async () => {
    const props = makeProps({ styleRule: "旧规则" });
    const view = render(<RegionStyleRulePanel {...props} />);
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );

    view.rerender(
      <RegionStyleRulePanel {...makeProps({ ...props, disabled: true })} />,
    );

    expect(screen.getByLabelText("视觉样式筛选规则")).toBeDisabled();
    expect(screen.getByRole("button", { name: "清空规则" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "排除这类样式" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "仅识别这类样式" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("checkbox", { name: "采样当前视频帧（按当前框裁剪）" }),
    ).toBeDisabled();
    expect(screen.getByLabelText("添加主样本图片")).toBeDisabled();
    expect(screen.getByLabelText("添加对比样本图片")).toBeDisabled();
    expect(screen.getByRole("button", { name: "删除主样本 1" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "AI 分析样式" })).toBeDisabled();
  });
});

describe("RegionStyleRulePanel 一键同步反向规则到其他框", () => {
  it("框 3 分析白名单后，一键把 excludeStyleRule 同步给无规则框 2，且不重复调用 AI", async () => {
    const keepRule = "仅识别 OST 花体字幕";
    const excludeRule = "排除 OST 花体字幕";
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        usable: true,
        autoApply: true,
        warning: "",
        styleRule: keepRule,
        excludeStyleRule: excludeRule,
        keepStyleRule: keepRule,
      }),
    );
    const onApplyStyleRuleToRegion = vi.fn();
    const { props } = renderPanel({
      regionId: "box-3",
      otherRegions: [
        { id: "box-2", slot: 2, label: "区域框 2", hasStyleRule: false },
      ],
      onApplyStyleRuleToRegion,
    });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("ost.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));

    await waitFor(() => {
      expect(props.onChangeStyleRule).toHaveBeenCalledWith("box-3", keepRule);
    });
    await waitFor(() => {
      expect(
        screen.getByText("让其他框排除这类样式（不重复调 AI）"),
      ).toBeInTheDocument();
    });
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    expect(onApplyStyleRuleToRegion).not.toHaveBeenCalled();

    fireEvent.click(
      screen.getByRole("button", { name: "应用到 区域框 2" }),
    );
    expect(onApplyStyleRuleToRegion).toHaveBeenCalledTimes(1);
    expect(onApplyStyleRuleToRegion).toHaveBeenCalledWith("box-2", excludeRule);
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    expect(screen.getByText("已应用到 区域框 2")).toBeInTheDocument();
  });

  it("排除意图分析后提示反向为仅识别；已有规则的目标框需内联确认，取消不写入，确认后才覆盖", async () => {
    const excludeRule = "排除花体字幕";
    const keepRule = "仅识别花体字幕";
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        usable: true,
        autoApply: true,
        warning: "",
        styleRule: excludeRule,
        excludeStyleRule: excludeRule,
        keepStyleRule: keepRule,
      }),
    );
    const onApplyStyleRuleToRegion = vi.fn();
    renderPanel({
      regionId: "box-1",
      otherRegions: [
        { id: "box-2", slot: 2, label: "区域框 2", hasStyleRule: true },
      ],
      onApplyStyleRuleToRegion,
    });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));

    await waitFor(() => {
      expect(
        screen.getByText("让其他框仅识别这类样式（不重复调 AI）"),
      ).toBeInTheDocument();
    });

    fireEvent.click(
      screen.getByRole("button", { name: "应用到 区域框 2" }),
    );
    expect(onApplyStyleRuleToRegion).not.toHaveBeenCalled();
    expect(
      screen.getByText("区域框 2 已有规则，确认覆盖？"),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    expect(onApplyStyleRuleToRegion).not.toHaveBeenCalled();
    expect(
      screen.queryByText("区域框 2 已有规则，确认覆盖？"),
    ).not.toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", { name: "应用到 区域框 2" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "确认覆盖" }));
    expect(onApplyStyleRuleToRegion).toHaveBeenCalledTimes(1);
    expect(onApplyStyleRuleToRegion).toHaveBeenCalledWith("box-2", keepRule);
    expect(
      screen.getByText("已覆盖 区域框 2 的规则"),
    ).toBeInTheDocument();
  });

  it("disabled=true 时同步按钮禁用，点击不触发回调", async () => {
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        usable: true,
        autoApply: true,
        warning: "",
        styleRule: "排除花体",
        excludeStyleRule: "排除花体",
        keepStyleRule: "仅识别花体",
      }),
    );
    const onApplyStyleRuleToRegion = vi.fn();
    const props = makeProps({
      otherRegions: [
        { id: "box-2", slot: 2, label: "区域框 2", hasStyleRule: false },
      ],
      onApplyStyleRuleToRegion,
    });
    const view = render(<RegionStyleRulePanel {...props} />);
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("main.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: "应用到 区域框 2" }),
      ).toBeInTheDocument();
    });

    view.rerender(
      <RegionStyleRulePanel {...makeProps({ ...props, disabled: true })} />,
    );
    const syncButton = screen.getByRole("button", {
      name: "应用到 区域框 2",
    });
    expect(syncButton).toBeDisabled();
    fireEvent.click(syncButton);
    expect(onApplyStyleRuleToRegion).not.toHaveBeenCalled();
  });

  it("改变样本后清空覆盖确认态与同步反馈", async () => {
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        usable: true,
        autoApply: true,
        warning: "",
        styleRule: "排除花体",
        excludeStyleRule: "排除花体",
        keepStyleRule: "仅识别花体",
      }),
    );
    const onApplyStyleRuleToRegion = vi.fn();
    renderPanel({
      otherRegions: [
        { id: "box-2", slot: 2, label: "区域框 2", hasStyleRule: false },
      ],
      onApplyStyleRuleToRegion,
    });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: "应用到 区域框 2" }),
      ).toBeInTheDocument();
    });
    fireEvent.click(
      screen.getByRole("button", { name: "应用到 区域框 2" }),
    );
    expect(screen.getByText("已应用到 区域框 2")).toBeInTheDocument();

    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m2.png")],
      "主样本",
      2,
    );
    expect(
      screen.queryByText("已应用到 区域框 2"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("group", { name: "同步反向规则到其他框" }),
    ).not.toBeInTheDocument();
  });
});

describe("RegionStyleRulePanel 状态竞态与并发修复", () => {
  it("切换意图后旧请求即使成功返回也不得覆盖规则、写反馈或写缓存", async () => {
    const pending = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule).mockReturnValueOnce(pending.promise);
    const { props } = renderPanel({
      regionId: "box-1",
      styleRule: "已有规则",
    });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );

    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));

    await act(async () => {
      pending.resolve(
        makeResult({
          usable: true,
          autoApply: true,
          warning: "",
          styleRule: "旧请求规则",
          excludeStyleRule: "旧请求排除规则",
          keepStyleRule: "旧请求保留规则",
        }),
      );
      await pending.promise;
    });

    expect(props.onChangeStyleRule).not.toHaveBeenCalled();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("已有规则");
    expect(
      screen.queryByText("已根据样本分析自动套用规则"),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("旧请求规则")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "排除这类样式" }));
    expect(props.onChangeStyleRule).not.toHaveBeenCalled();
    expect(
      screen.queryByText("已复用同组样式特征并套用对称规则"),
    ).not.toBeInTheDocument();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("已有规则");
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
  });

  it("切走再切回并启动新请求后，旧请求 reject 不得显示错误也不得关闭新请求加载态", async () => {
    const first = deferred<AnalyzeRegionStyleRuleResult>();
    const second = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule)
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);
    const { props } = renderPanel({ regionId: "box-1" });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );

    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    fireEvent.click(screen.getByRole("button", { name: "排除这类样式" }));
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(2);
    expect(screen.getByText("正在分析样本，请稍候…")).toBeInTheDocument();

    await act(async () => {
      first.reject(new Error("旧请求失败"));
      try {
        await first.promise;
      } catch {
        // 旧请求失败应由组件静默丢弃。
      }
    });

    expect(
      screen.queryByText(/样式分析失败/),
    ).not.toBeInTheDocument();
    expect(screen.getByText("正在分析样本，请稍候…")).toBeInTheDocument();
    expect(props.onChangeStyleRule).not.toHaveBeenCalled();

    await act(async () => {
      second.resolve(
        makeResult({
          usable: true,
          autoApply: true,
          warning: "",
          styleRule: "新请求规则",
          excludeStyleRule: "新请求规则",
          keepStyleRule: "新请求保留规则",
        }),
      );
      await second.promise;
    });
    expect(props.onChangeStyleRule).toHaveBeenCalledWith(
      "box-1",
      "新请求规则",
    );
  });

  it("勾选当前帧后时间戳变化使旧请求失效，再次分析发送新时间戳", async () => {
    const first = deferred<AnalyzeRegionStyleRuleResult>();
    const second = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule)
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);
    const onChangeStyleRule = vi.fn();
    const baseProps = makeProps({
      regionId: "box-1",
      videoPath: "/videos/movie.mkv",
      previewTimeSec: 12.5,
      roi: ROI,
      onChangeStyleRule,
    });
    const view = render(<RegionStyleRulePanel {...baseProps} />);
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );
    fireEvent.click(
      screen.getByRole("checkbox", {
        name: "采样当前视频帧（按当前框裁剪）",
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(vi.mocked(analyzeRegionStyleRule).mock.calls[0][0].timestampSec).toBe(
      12.5,
    );

    view.rerender(
      <RegionStyleRulePanel {...baseProps} previewTimeSec={13.0} />,
    );

    await act(async () => {
      first.resolve(
        makeResult({
          usable: true,
          autoApply: true,
          warning: "",
          styleRule: "12.5 秒旧规则",
          excludeStyleRule: "12.5 秒旧规则",
          keepStyleRule: "12.5 秒旧保留",
        }),
      );
      await first.promise;
    });
    expect(onChangeStyleRule).not.toHaveBeenCalled();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("");
    expect(screen.queryByText("12.5 秒旧规则")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(2);
    expect(vi.mocked(analyzeRegionStyleRule).mock.calls[1][0].timestampSec).toBe(
      13.0,
    );
    await act(async () => {
      second.resolve(
        makeResult({
          usable: true,
          autoApply: true,
          warning: "",
          styleRule: "13秒新规则",
          excludeStyleRule: "13秒新规则",
          keepStyleRule: "13秒新保留",
        }),
      );
      await second.promise;
    });
  });

  it("当前帧 ROI 坐标数值变化后清空缓存与同步入口，切意图不再复用旧结果", async () => {
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        usable: true,
        autoApply: true,
        warning: "",
        styleRule: "排除花体",
        excludeStyleRule: "排除花体",
        keepStyleRule: "仅识别花体",
      }),
    );
    const onChangeStyleRule = vi.fn();
    const otherRegions = [
      { id: "box-2", slot: 2, label: "区域框 2", hasStyleRule: false },
    ];
    const baseProps = makeProps({
      regionId: "box-1",
      videoPath: "/videos/movie.mkv",
      previewTimeSec: 12.5,
      roi: ROI,
      otherRegions,
      onApplyStyleRuleToRegion: vi.fn(),
      onChangeStyleRule,
    });
    const view = render(<RegionStyleRulePanel {...baseProps} />);
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );
    fireEvent.click(
      screen.getByRole("checkbox", {
        name: "采样当前视频帧（按当前框裁剪）",
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(onChangeStyleRule).toHaveBeenCalledWith("box-1", "排除花体");
    });
    expect(
      screen.getByRole("group", { name: "同步反向规则到其他框" }),
    ).toBeInTheDocument();

    view.rerender(
      <RegionStyleRulePanel
        {...baseProps}
        roi={{ ...ROI, x: ROI.x + 0.05 }}
      />,
    );
    expect(
      screen.queryByRole("group", { name: "同步反向规则到其他框" }),
    ).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    expect(onChangeStyleRule).toHaveBeenCalledTimes(1);
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("排除花体");
  });

  it("勾选当前帧时 ROI 仅换对象引用但数值不变不失效；未勾选时预览变化不复用失效", async () => {
    const pending = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule).mockReturnValueOnce(pending.promise);
    const onChangeStyleRule = vi.fn();
    const baseProps = makeProps({
      regionId: "box-1",
      videoPath: "/videos/movie.mkv",
      previewTimeSec: 12.5,
      roi: ROI,
      onChangeStyleRule,
    });
    const view = render(<RegionStyleRulePanel {...baseProps} />);
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );
    fireEvent.click(
      screen.getByRole("checkbox", {
        name: "采样当前视频帧（按当前框裁剪）",
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);

    view.rerender(
      <RegionStyleRulePanel {...baseProps} roi={{ ...ROI }} />,
    );
    expect(screen.getByText("正在分析样本，请稍候…")).toBeInTheDocument();
    await act(async () => {
      pending.resolve(
        makeResult({
          usable: true,
          autoApply: true,
          warning: "",
          styleRule: "同坐标规则",
          excludeStyleRule: "同坐标规则",
          keepStyleRule: "同坐标保留",
        }),
      );
      await pending.promise;
    });
    expect(onChangeStyleRule).toHaveBeenCalledWith("box-1", "同坐标规则");
  });

  it("未勾选当前帧时预览时间与 ROI 变化不影响外部样本缓存复用", async () => {
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        usable: true,
        autoApply: true,
        warning: "",
        styleRule: "外部排除规则",
        excludeStyleRule: "外部排除规则",
        keepStyleRule: "外部仅识别规则",
      }),
    );
    const onChangeStyleRule = vi.fn();
    const baseProps = makeProps({
      regionId: "box-1",
      videoPath: "/videos/movie.mkv",
      previewTimeSec: 12.5,
      roi: ROI,
      onChangeStyleRule,
    });
    const view = render(<RegionStyleRulePanel {...baseProps} />);
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(onChangeStyleRule).toHaveBeenCalledWith("box-1", "外部排除规则");
    });
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);

    view.rerender(
      <RegionStyleRulePanel
        {...baseProps}
        previewTimeSec={99}
        roi={{ ...ROI, w: ROI.w + 0.1 }}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
    expect(onChangeStyleRule).toHaveBeenLastCalledWith(
      "box-1",
      "外部仅识别规则",
    );
  });

  it("并发读取图片共享容量预留，倒序完成后主样本最多 3 张、对比样本最多 2 张", async () => {
    stubControlledFileReader();
    renderPanel({ regionId: "box-1", styleRule: "已有规则" });
    expandPanel();

    const mainInput = screen.getByLabelText("添加主样本图片");
    selectFiles(mainInput, [imageFile("m1.png"), imageFile("m2.png")]);
    expect(ControlledFileReader.instances).toHaveLength(2);
    selectFiles(mainInput, [imageFile("m3.png"), imageFile("m4.png")]);
    expect(ControlledFileReader.instances).toHaveLength(3);
    expect(
      screen.getByText(/主样本图最多 3 张/),
    ).toBeInTheDocument();

    await act(async () => {
      ControlledFileReader.instances[2].finish();
      ControlledFileReader.instances[1].finish();
      ControlledFileReader.instances[0].finish();
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getAllByAltText(/^主样本 \d+ 预览$/)).toHaveLength(3);
    });

    const contrastInput = screen.getByLabelText("添加对比样本图片");
    selectFiles(contrastInput, [
      imageFile("c1.png"),
      imageFile("c2.png"),
    ]);
    expect(ControlledFileReader.instances).toHaveLength(5);
    selectFiles(contrastInput, [
      imageFile("c3.png"),
      imageFile("c4.png"),
    ]);
    expect(ControlledFileReader.instances).toHaveLength(5);
    expect(
      screen.getByText(/对比样本图最多 2 张/),
    ).toBeInTheDocument();

    await act(async () => {
      ControlledFileReader.instances[4].finish();
      ControlledFileReader.instances[3].finish();
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getAllByAltText(/^对比样本 \d+ 预览$/)).toHaveLength(2);
    });
  });

  it("读取期间共享上限拒绝当前帧、禁止分析，旧分析返回也不得写入", async () => {
    const pending = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule).mockReturnValueOnce(pending.promise);
    const onChangeStyleRule = vi.fn();
    renderPanel({
      regionId: "box-1",
      videoPath: "/videos/movie.mkv",
      previewTimeSec: 12.5,
      roi: ROI,
      onChangeStyleRule,
    });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png"), imageFile("m2.png")],
      "主样本",
      2,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);

    stubControlledFileReader();
    selectFiles(screen.getByLabelText("添加主样本图片"), [
      imageFile("m3.png"),
    ]);
    expect(ControlledFileReader.instances).toHaveLength(1);

    const captureCheckbox = screen.getByRole("checkbox", {
      name: "采样当前视频帧（按当前框裁剪）",
    });
    fireEvent.click(captureCheckbox);
    expect(captureCheckbox).not.toBeChecked();
    expect(
      screen.getByText(/主样本图最多 3 张（含当前帧采样）/),
    ).toBeInTheDocument();

    const analyzeButton = screen.getByRole("button", { name: "AI 分析样式" });
    expect(analyzeButton).toBeDisabled();
    fireEvent.click(analyzeButton);
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);

    await act(async () => {
      pending.resolve(
        makeResult({
          usable: true,
          autoApply: true,
          warning: "",
          styleRule: "读取期间旧分析规则",
          excludeStyleRule: "读取期间旧分析规则",
          keepStyleRule: "读取期间旧保留",
        }),
      );
      await pending.promise;
    });
    expect(onChangeStyleRule).not.toHaveBeenCalled();
    expect(screen.getByLabelText("视觉样式筛选规则")).toHaveValue("");
    expect(
      screen.queryByText("读取期间旧分析规则"),
    ).not.toBeInTheDocument();

    await act(async () => {
      ControlledFileReader.instances[0].finish();
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getAllByAltText(/^主样本 \d+ 预览$/)).toHaveLength(3);
    });
    expect(screen.getByRole("button", { name: "AI 分析样式" })).toBeEnabled();
  });

  it("读取完成前切换区域会丢弃结果，读取失败会释放预留名额", async () => {
    stubControlledFileReader();
    const onChangeStyleRule = vi.fn();
    const view = render(
      <RegionStyleRulePanel
        {...makeProps({ regionId: "box-1", onChangeStyleRule })}
      />,
    );
    expandPanel();
    selectFiles(screen.getByLabelText("添加主样本图片"), [
      imageFile("m1.png"),
    ]);
    expect(ControlledFileReader.instances).toHaveLength(1);

    view.rerender(
      <RegionStyleRulePanel
        {...makeProps({ regionId: "box-2", onChangeStyleRule })}
      />,
    );
    await act(async () => {
      ControlledFileReader.instances[0].finish();
      await Promise.resolve();
      await Promise.resolve();
    });
    expandPanel();
    expect(
      screen.queryAllByAltText(/^主样本 \d+ 预览$/),
    ).toHaveLength(0);
    expect(await screen.findByText("主样本（0 / 3）")).toBeInTheDocument();

    // 失败释放名额：一批 2 张中一张失败后，名额释放可继续接受 2 张。
    ControlledFileReader.instances = [];
    selectFiles(screen.getByLabelText("添加主样本图片"), [
      imageFile("f1.png"),
      imageFile("f2.png"),
    ]);
    expect(ControlledFileReader.instances).toHaveLength(2);
    await act(async () => {
      ControlledFileReader.instances[0].fail();
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getByText(/读取图片失败/)).toBeInTheDocument();
    });

    selectFiles(screen.getByLabelText("添加主样本图片"), [
      imageFile("ok1.png"),
      imageFile("ok2.png"),
    ]);
    expect(ControlledFileReader.instances).toHaveLength(4);
    await act(async () => {
      ControlledFileReader.instances[3].finish();
      ControlledFileReader.instances[2].finish();
      ControlledFileReader.instances[1].finish();
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(screen.getAllByAltText(/^主样本 \d+ 预览$/)).toHaveLength(2);
    });
  });

  it("覆盖确认绑定意图与规则：切意图清除确认且不恢复，重新确认后写入当前方向反向规则", async () => {
    const excludeRule = "排除 OST 花体";
    const keepRule = "仅识别 OST 花体";
    vi.mocked(analyzeRegionStyleRule).mockResolvedValue(
      makeResult({
        usable: true,
        autoApply: true,
        warning: "",
        styleRule: keepRule,
        excludeStyleRule: excludeRule,
        keepStyleRule: keepRule,
      }),
    );
    const onApplyStyleRuleToRegion = vi.fn();
    const onChangeStyleRule = vi.fn();
    renderPanel({
      regionId: "box-3",
      styleRule: "已有规则",
      otherRegions: [
        { id: "box-2", slot: 2, label: "区域框 2", hasStyleRule: true },
      ],
      onApplyStyleRuleToRegion,
      onChangeStyleRule,
    });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("ost.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await waitFor(() => {
      expect(onChangeStyleRule).toHaveBeenCalledWith("box-3", keepRule);
    });

    fireEvent.click(
      screen.getByRole("button", { name: "应用到 区域框 2" }),
    );
    expect(
      screen.getByText("区域框 2 已有规则，确认覆盖？"),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "排除这类样式" }));
    expect(
      screen.queryByText("区域框 2 已有规则，确认覆盖？"),
    ).not.toBeInTheDocument();
    expect(onApplyStyleRuleToRegion).not.toHaveBeenCalled();
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: "仅识别这类样式" }));
    expect(
      screen.queryByText("区域框 2 已有规则，确认覆盖？"),
    ).not.toBeInTheDocument();
    expect(onApplyStyleRuleToRegion).not.toHaveBeenCalled();

    fireEvent.click(
      screen.getByRole("button", { name: "应用到 区域框 2" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "确认覆盖" }));
    expect(onApplyStyleRuleToRegion).toHaveBeenCalledTimes(1);
    expect(onApplyStyleRuleToRegion).toHaveBeenCalledWith("box-2", excludeRule);
    expect(analyzeRegionStyleRule).toHaveBeenCalledTimes(1);
  });

  it("卸载后延迟分析 resolve/reject 不报错且不调用回调", async () => {
    const resolvePending = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule).mockReturnValueOnce(
      resolvePending.promise,
    );
    const onChangeResolve = vi.fn();
    const firstView = render(
      <RegionStyleRulePanel
        {...makeProps({ regionId: "box-1", onChangeStyleRule: onChangeResolve })}
      />,
    );
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("r1.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    firstView.unmount();
    await act(async () => {
      resolvePending.resolve(makeResult({ styleRule: "卸载后规则" }));
      await resolvePending.promise;
    });
    expect(onChangeResolve).not.toHaveBeenCalled();

    const rejectPending = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule).mockReturnValueOnce(
      rejectPending.promise,
    );
    const onChangeReject = vi.fn();
    const secondView = render(
      <RegionStyleRulePanel
        {...makeProps({ regionId: "box-2", onChangeStyleRule: onChangeReject })}
      />,
    );
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("r2.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    secondView.unmount();
    await act(async () => {
      rejectPending.reject(new Error("卸载后失败"));
      try {
        await rejectPending.promise;
      } catch {
        // 预期拒绝，不应产生未捕获异常或状态更新。
      }
    });
    expect(onChangeReject).not.toHaveBeenCalled();
  });

  it("analyzing 期间同步按钮与已打开的覆盖确认均不可提交", async () => {
    const first = deferred<AnalyzeRegionStyleRuleResult>();
    const second = deferred<AnalyzeRegionStyleRuleResult>();
    vi.mocked(analyzeRegionStyleRule)
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);
    const onApplyStyleRuleToRegion = vi.fn();
    renderPanel({
      regionId: "box-1",
      otherRegions: [
        { id: "box-2", slot: 2, label: "区域框 2", hasStyleRule: true },
      ],
      onApplyStyleRuleToRegion,
    });
    expandPanel();
    await addSamplesViaInput(
      "添加主样本图片",
      [imageFile("m1.png")],
      "主样本",
      1,
    );
    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    await act(async () => {
      first.resolve(
        makeResult({
          usable: true,
          autoApply: true,
          warning: "",
          styleRule: "排除花体",
          excludeStyleRule: "排除花体",
          keepStyleRule: "仅识别花体",
        }),
      );
      await first.promise;
    });
    await waitFor(() => {
      expect(
        screen.getByRole("button", { name: "应用到 区域框 2" }),
      ).toBeInTheDocument();
    });

    fireEvent.click(
      screen.getByRole("button", { name: "应用到 区域框 2" }),
    );
    expect(
      screen.getByText("区域框 2 已有规则，确认覆盖？"),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "AI 分析样式" }));
    expect(screen.getByText("正在分析样本，请稍候…")).toBeInTheDocument();

    const applyButton = screen.getByRole("button", {
      name: "应用到 区域框 2",
    });
    const confirmButton = screen.getByRole("button", { name: "确认覆盖" });
    const cancelButton = screen.getByRole("button", { name: "取消" });
    expect(applyButton).toBeDisabled();
    expect(confirmButton).toBeDisabled();
    expect(cancelButton).toBeDisabled();
    fireEvent.click(confirmButton);
    expect(onApplyStyleRuleToRegion).not.toHaveBeenCalled();

    await act(async () => {
      second.resolve(
        makeResult({
          usable: true,
          autoApply: true,
          warning: "",
          styleRule: "排除花体",
          excludeStyleRule: "排除花体",
          keepStyleRule: "仅识别花体",
        }),
      );
      await second.promise;
    });
  });
});
