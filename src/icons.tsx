import { createElement, type ComponentType } from 'react';
import {
  ArrowsClockwise,
  ArrowsLeftRight,
  ArrowsOutSimple,
  ArrowCounterClockwise,
  ArrowSquareOut,
  BookmarkSimple,
  Buildings,
  CaretDown,
  CaretRight,
  Check,
  CheckCircle,
  CircleNotch,
  CirclesFour,
  Copy,
  Cpu,
  DotsSixVertical,
  Faders as PhosphorFaders,
  Download as PhosphorDownload,
  Fire,
  FileArrowUp,
  FloppyDisk,
  FolderOpen,
  FolderSimplePlus,
  GearSix,
  Hash,
  Headphones,
  Heart,
  Info,
  Keyboard,
  Lightning,
  MagnifyingGlass,
  Microphone,
  Moon,
  Palette as PhosphorPalette,
  PencilSimple,
  Plus,
  Power,
  Pulse,
  SlidersHorizontal,
  Sparkle,
  SpeakerHigh,
  SpeakerSlash,
  Stack,
  Sun,
  TagSimple,
  Translate,
  Trash,
  Warning,
  Waveform,
  X,
  type IconProps,
} from '@phosphor-icons/react';

type Glyph = ComponentType<IconProps>;
type BrandedIconProps = IconProps & { strokeWidth?: number };

/** Keep existing call sites compact while using Phosphor's expressive duotone weight. */
const branded = (GlyphComponent: Glyph) => {
  const BrandedIcon = ({ strokeWidth: _strokeWidth, weight = 'duotone', ...props }: BrandedIconProps) =>
    createElement(GlyphComponent, { weight, ...props });
  BrandedIcon.displayName = 'BrandedPhosphorIcon';
  return BrandedIcon;
};

export const Activity = branded(Pulse);
export const AlertTriangle = branded(Warning);
export const ArrowLeftRight = branded(ArrowsLeftRight);
export const AudioWaveform = branded(Waveform);
export const Bookmark = branded(BookmarkSimple);
export const Boxes = branded(CirclesFour);
export const Building2 = branded(Buildings);
export const CheckCircle2 = branded(CheckCircle);
export const ChevronDown = branded(CaretDown);
export const ChevronRight = branded(CaretRight);
export const ExternalLink = branded(ArrowSquareOut);
export const FileUp = branded(FileArrowUp);
export const Flame = branded(Fire);
export const FolderCog = branded(FolderSimplePlus);
export const GripVertical = branded(DotsSixVertical);
export const Languages = branded(Translate);
export const Layers = branded(Stack);
export const Loader2 = branded(CircleNotch);
export const Maximize2 = branded(ArrowsOutSimple);
export const Mic = branded(Microphone);
export const Pencil = branded(PencilSimple);
export const RefreshCw = branded(ArrowsClockwise);
export const RotateCcw = branded(ArrowCounterClockwise);
export const RotateCw = branded(ArrowsClockwise);
export const Save = branded(FloppyDisk);
export const Search = branded(MagnifyingGlass);
export const Settings2 = branded(GearSix);
export const Sliders = branded(SlidersHorizontal);
export const Sparkles = branded(Sparkle);
export const Trash2 = branded(Trash);
export const Tag = branded(TagSimple);
export const Download = branded(PhosphorDownload);
export const Palette = branded(PhosphorPalette);
export const Faders = branded(PhosphorFaders);
export const Volume2 = branded(SpeakerHigh);
export const VolumeX = branded(SpeakerSlash);
export const Zap = branded(Lightning);

export { Check, Copy, Cpu, FolderOpen, Hash, Headphones, Heart, Info, Keyboard, Moon, Plus, Power, SlidersHorizontal, Sun, X };
