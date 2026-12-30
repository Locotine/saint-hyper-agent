// FILE: MoveToSpaceMenu.tsx
// Purpose: The "Move to space" submenu of a project's right-click menu, for this computer's
//          projects and a connected host's.
// Layer: Sidebar UI
// Exports: MoveToSpaceMenu

import { SpaceId } from "@saint/contracts";

import { AddPlusIcon, GlobeIcon } from "~/lib/icons";
import {
  spaceDisplayIcon,
  spaceKey,
  VOID_SPACE_KEY,
  type VoidSpacePresentation,
} from "~/lib/spaceGrouping";
import type { FiledSpace } from "~/remoteProjectSpacesStore";
import type { Space } from "~/types";
import { ComposerPickerMenuSubPopup } from "./chat/ComposerPickerMenuPopup";
import {
  SIDEBAR_CONTEXT_MENU_ICON_CLASS_NAME,
  SIDEBAR_CONTEXT_MENU_ITEM_CLASS_NAME,
  SidebarContextMenuIcon,
} from "./sidebarContextMenuStyles";
import { SpaceIcon } from "./SpaceIcon";
import {
  MenuItem,
  MenuRadioGroup,
  MenuRadioItem,
  MenuSeparator,
  MenuSub,
  MenuSubTrigger,
} from "./ui/menu";

const EVERY_SPACE_KEY = "every-space";

export function MoveToSpaceMenu(props: {
  /** The project's current Space; undefined when it lists in every one. */
  value: FiledSpace;
  spaces: readonly Space[];
  voidSpace: VoidSpacePresentation;
  /** Offers "Every space", for projects that need not be filed (a connected host's). */
  allowEverySpace?: boolean;
  onSelect: (spaceId: FiledSpace) => void;
  onNewSpace?: (() => void) | undefined;
}) {
  const { value, spaces, voidSpace, onNewSpace } = props;
  return (
    <MenuSub keepOpenOnFocusOut>
      <MenuSubTrigger className={SIDEBAR_CONTEXT_MENU_ITEM_CLASS_NAME}>
        {/* The glyph is the project's current space, so the row doubles as a
            read-out of where it lives today. It wears the same secondary tone
            as every other leading glyph in this menu. */}
        {value === undefined ? (
          <SidebarContextMenuIcon icon={GlobeIcon} />
        ) : (
          <span className={SIDEBAR_CONTEXT_MENU_ICON_CLASS_NAME}>
            <SpaceIcon icon={spaceDisplayIcon(value, spaces, voidSpace)} />
          </span>
        )}
        <span>Move to space</span>
      </MenuSubTrigger>
      <ComposerPickerMenuSubPopup className="min-w-48">
        <MenuRadioGroup
          value={value === undefined ? EVERY_SPACE_KEY : spaceKey(value)}
          onValueChange={(next) => {
            props.onSelect(
              next === EVERY_SPACE_KEY
                ? undefined
                : next === VOID_SPACE_KEY
                  ? null
                  : SpaceId.makeUnsafe(next),
            );
          }}
        >
          {props.allowEverySpace ? (
            <MenuRadioItem value={EVERY_SPACE_KEY}>
              <GlobeIcon className="size-3.5" />
              <span className="min-w-0 truncate">Every space</span>
            </MenuRadioItem>
          ) : null}
          <MenuRadioItem value={VOID_SPACE_KEY}>
            <SpaceIcon icon={voidSpace.icon} className="size-3.5" />
            <span className="min-w-0 truncate">{voidSpace.name}</span>
          </MenuRadioItem>
          {spaces.map((space) => (
            <MenuRadioItem key={space.id} value={space.id}>
              <SpaceIcon icon={space.icon} className="size-3.5" />
              <span className="min-w-0 truncate">{space.name}</span>
            </MenuRadioItem>
          ))}
        </MenuRadioGroup>
        {onNewSpace ? (
          <>
            <MenuSeparator />
            <MenuItem className={SIDEBAR_CONTEXT_MENU_ITEM_CLASS_NAME} onClick={onNewSpace}>
              <SidebarContextMenuIcon icon={AddPlusIcon} />
              <span>New space…</span>
            </MenuItem>
          </>
        ) : null}
      </ComposerPickerMenuSubPopup>
    </MenuSub>
  );
}
