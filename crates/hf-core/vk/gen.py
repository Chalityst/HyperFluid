"""Writes src/vk/table.rs: how Vulkan's structures lie in memory and which
commands take what, from Khronos' registry.

    python gen.py vk.xml names.txt > ../src/vk/table.rs

names.txt lists the structures and commands (with their numbers) that
the driver in Google's image knows. vk.xml is Khronos' own, with the Android
emulator's additions: the one in gfxstream's sources."""
import re, sys, xml.etree.ElementTree as X

HANDLE, PLAIN, STRUCT = 'handle', 'plain', 'struct'
BASE = dict(void=(1, 1), char=(1, 1), float=(4, 4), double=(8, 8), int8_t=(1, 1), uint8_t=(1, 1), int16_t=(2, 2), uint16_t=(2, 2),
            int32_t=(4, 4), uint32_t=(4, 4), int64_t=(8, 8), uint64_t=(8, 8), size_t=(8, 8), int=(4, 4), HANDLE=(8, 8), DWORD=(4, 4),
            AHardwareBuffer=(8, 8), LPCWSTR=(8, 8), HWND=(8, 8), HINSTANCE=(8, 8), HMONITOR=(8, 8), SECURITY_ATTRIBUTES=(8, 8))

class Registry:
    def __init__(self, path):
        self.root = X.parse(path).getroot()
        ok = lambda e: 'vulkan' in e.get('api', 'vulkan').split(',')
        self.types, self.consts, self.commands = {}, {}, {}
        for t in self.root.find('types'):
            if ok(t) and t.tag == 'type':
                n = t.get('name') or t.findtext('name')
                if n: self.types.setdefault(n, t)
        for e in self.root.iter('enums'):
            for c in e.findall('enum'):
                if c.get('value'): self.consts[c.get('name')] = c.get('value')
        self.stypes = {}
        for e in self.root.iter('enum'):
            n = e.get('name', '')
            if not n.startswith('VK_STRUCTURE_TYPE_'): continue
            if e.get('value'): v = int(e.get('value'), 0)
            elif e.get('offset'):
                x = e.get('extnumber') or self.ext(e)
                if x is None: continue
                v = 1000000000 + (int(x) - 1) * 1000 + int(e.get('offset'))
            else: continue
            self.stypes.setdefault(n, v)
        for e in self.root.iter('enum'):
            n = e.get('name', '')
            if n.startswith('VK_STRUCTURE_TYPE_') and e.get('alias') in self.stypes: self.stypes.setdefault(n, self.stypes[e.get('alias')])
        for c in self.root.find('commands'):
            if not ok(c): continue
            if c.get('alias'): self.commands[c.get('name')] = c.get('alias')
            else: self.commands[c.find('proto').findtext('name')] = c
        self.memo = {}

    def ext(self, enum):
        if not hasattr(self, 'numbers'):
            self.numbers = {id(e): x.get('number') for x in self.root.iter('extension') for e in x.iter('enum')}
        return self.numbers.get(id(enum))

    def real(self, n):
        t = self.types.get(n)
        while t is not None and t.get('alias'): n = t.get('alias'); t = self.types.get(n)
        return n

    def kind(self, n):
        n = self.real(n); t = self.types.get(n)
        if n in BASE or t is None: return PLAIN
        return {'handle': HANDLE, 'struct': STRUCT, 'union': STRUCT}.get(t.get('category'), PLAIN)

    def size(self, n):
        n = self.real(n)
        if n in BASE: return BASE[n]
        if n.startswith('PFN_'): return 8, 8
        t = self.types[n]; c = t.get('category')
        if c in ('handle', 'funcpointer'): return 8, 8
        if c == 'enum': return 4, 4
        if c in ('bitmask', 'basetype'):
            u = t.findtext('type')
            if u and u.startswith('VK_DEFINE'): return 8, 8
            return self.size(u) if u else (8, 8)
        return self.struct(n)[:2]

    def member(self, m):
        text = ''.join(m.itertext()) if m.find('comment') is None else ''.join((m.text or '',) + tuple((c.text or '') + (c.tail or '') for c in m if c.tag != 'comment'))
        name, ty = m.findtext('name'), self.real(m.findtext('type'))
        n = 1
        for d in re.findall(r'\[(\w+)\]', text): n *= int(self.consts.get(d, d), 0) if not d.isdigit() else int(d)
        bits = re.search(r':(\d+)\s*$', text)
        return dict(name=name, type=ty, stars=text.count('*'), n=n, array='[' in text, bits=int(bits[1]) if bits else 0,
                    len=m.get('altlen') or m.get('len'), optional=(m.get('optional') or 'false').split(','), const='const' in text, values=m.get('values'), selector=m.get('selector'))

    def struct(self, n):
        """(size, alignment, members with their places)"""
        if n in self.memo: return self.memo[n]
        t = self.types[n]; at, al, out, bit = 0, 1, [], 0
        for m in t.findall('member'):
            if 'vulkan' not in m.get('api', 'vulkan').split(','): continue
            m = self.member(m); s, a = (8, 8) if m['stars'] else self.size(m['type'])
            m['size'] = s
            if m['bits']:
                if bit % 32 == 0: at = -(-at // a) * a; m['at'] = at; at += s; m['first'] = True
                else: m['at'] = at - s; m['first'] = False
                bit += m['bits']
            elif t.get('category') == 'union': m['at'] = 0; at = max(at, s * m['n'])
            else: at = -(-at // a) * a; m['at'] = at; at += s * m['n']
            al = max(al, a); out.append(m)
        self.memo[n] = (-(-at // al) * al, al, out)
        return self.memo[n]

# Android's driver tells of these pointers whether they are there, though the
# registry does not call them optional.
TOLD = {('VkBufferCreateInfo', 'pQueueFamilyIndices'), ('VkImageCreateInfo', 'pQueueFamilyIndices'), ('VkWriteDescriptorSet', 'pTexelBufferView'),
        ('VkWriteDescriptorSet', 'pImageInfo'), ('VkWriteDescriptorSet', 'pBufferInfo'), ('VkRenderPassBeginInfo', 'pClearValues'),
        ('VkRenderingAreaInfo', 'pColorAttachmentFormats'), ('VkSwapchainCreateInfoKHR', 'pQueueFamilyIndices'),
        ('VkDescriptorSetLayoutBindingFlagsCreateInfo', 'pBindingFlags'), ('VkPipelineRenderingCreateInfo', 'pColorAttachmentFormats'),
        ('VkRenderingAttachmentLocationInfo', 'pColorAttachmentLocations'), ('VkSwapchainPresentFenceInfoKHR', 'pFences'),
        ('VkPhysicalDeviceImageDrmFormatModifierInfoEXT', 'pQueueFamilyIndices'), ('VkImageCompressionControlEXT', 'pFixedRateFlags')}
# The emulator's own commands ('?': told whether it is there; '[n]': so many; '!': an answer).
OWN = {
    'vkMapMemoryIntoAddressSpaceGOOGLE': 'r VkDevice device, VkDeviceMemory memory, uint64_t*?! pAddress',
    'vkBeginCommandBufferAsyncGOOGLE': 'VkCommandBuffer commandBuffer, VkCommandBufferBeginInfo* pBeginInfo',
    'vkEndCommandBufferAsyncGOOGLE': 'VkCommandBuffer commandBuffer',
    'vkResetCommandBufferAsyncGOOGLE': 'VkCommandBuffer commandBuffer, uint32_t flags',
    'vkCommandBufferHostSyncGOOGLE': 'VkCommandBuffer commandBuffer, uint32_t needHostSync, uint32_t sequenceNumber',
    'vkQueueHostSyncGOOGLE': 'VkQueue queue, uint32_t needHostSync, uint32_t sequenceNumber',
    'vkCreateImageWithRequirementsGOOGLE': 'r VkDevice device, VkImageCreateInfo* pCreateInfo, VkAllocationCallbacks* pAllocator, VkImage*! pImage, VkMemoryRequirements*! pMemoryRequirements',
    'vkCreateBufferWithRequirementsGOOGLE': 'r VkDevice device, VkBufferCreateInfo* pCreateInfo, VkAllocationCallbacks* pAllocator, VkBuffer*! pBuffer, VkMemoryRequirements*! pMemoryRequirements',
    'vkFreeMemorySyncGOOGLE': 'r VkDevice device, VkDeviceMemory memory, VkAllocationCallbacks* pAllocator',
    'vkQueueSubmitAsyncGOOGLE': 'VkQueue queue, uint32_t submitCount, VkSubmitInfo*[submitCount] pSubmits, VkFence fence',
    'vkQueueWaitIdleAsyncGOOGLE': 'VkQueue queue',
    'vkGetLinearImageLayoutGOOGLE': 'VkDevice device, VkFormat format, VkDeviceSize*! pOffset, VkDeviceSize*! pRowPitchAlignment',
    'vkGetLinearImageLayout2GOOGLE': 'VkDevice device, VkImageCreateInfo* pCreateInfo, VkDeviceSize*! pOffset, VkDeviceSize*! pRowPitchAlignment',
    'vkUpdateDescriptorSetWithTemplateSizedGOOGLE': 'VkDevice device, VkDescriptorSet descriptorSet, VkDescriptorUpdateTemplate descriptorUpdateTemplate, uint32_t images, uint32_t buffers, uint32_t views, uint32_t*?[images] a, uint32_t*?[buffers] b, uint32_t*?[views] c, VkDescriptorImageInfo*?[images] pImageInfos, VkDescriptorBufferInfo*?[buffers] pBufferInfos, VkBufferView*?[views] pBufferViews',
    'vkQueueFlushCommandsGOOGLE': 'VkQueue queue, VkCommandBuffer commandBuffer, VkDeviceSize dataSize, uint8_t*[dataSize] pData',
}
# (Whether it is there is told of wait semaphores.)
TOLD |= {('vkQueueSignalReleaseImageANDROID', 'pWaitSemaphores'), ('vkFreeCommandBuffers', 'pCommandBuffers'), ('vkFreeDescriptorSets', 'pDescriptorSets'),
         ('vkCmdBindVertexBuffers2', 'pBuffers'), ('vkCmdBeginTransformFeedbackEXT', 'pCounterBuffers'), ('vkCmdEndTransformFeedbackEXT', 'pCounterBuffers')}
# (And of these not, though the registry does.)
UNTOLD = {('VkPipelineColorBlendStateCreateInfo', 'pAttachments')} | {('VkGraphicsPipelineCreateInfo', 'p' + n) for n in ('Stages', 'VertexInputState', 'InputAssemblyState', 'RasterizationState')} | {('vkCmdBindDescriptorSets', 'pDescriptorSets'), ('vkCmdBindVertexBuffers', 'pBuffers')}

class Writer:
    def __init__(self, reg):
        self.r, self.structs, self.rows, self.handles = reg, {}, [], []

    def handle(self, n):
        if n not in self.handles: self.handles.append(n)
        return self.handles.index(n)

    def index(self, n):
        if n not in self.structs:
            self.structs[n] = len(self.rows); self.rows.append(None)
            size, _, ms = self.r.struct(n); t = self.r.types[n]
            if t.get('category') == 'union': ms = ms[:1]
            st = next((m['values'] for m in ms if m['name'] == 'sType' and m['values']), None)
            at = {m['name']: m for m in ms}
            fs = [f for f in (self.field(n, m, at) for m in ms) if f]
            self.rows[self.structs[n]] = (n, size, self.r.stypes.get(st, 0) if st else 0, fs)
        return self.structs[n]

    def count(self, m, at, command):
        l = m['len']
        if not l: return 'One'
        l = l.split(',')[0]
        if l == '1': return 'One'
        if l.startswith('codeSize'): return f"Quarter({at['codeSize']['at']})"
        if 'rasterizationSamples' in l: return f"Mask({at['rasterizationSamples']['at']})"
        if '->' in l:
            a, b = l.split('->'); inner = next(x for x in self.r.struct(at[a]['type'])[2] if x['name'] == b)
            return f"Via({at[a]['at']}, {inner['at']})"
        if l not in at: raise KeyError(l)
        c = at[l]
        if c['stars']: return f"Deref({c['at']}, {self.r.size(c['type'])[0]})"
        return f"At({c['at']}, {self.r.size(c['type'])[0]})"

    def field(self, owner, m, at, command=False):
        r, ty, a = self.r, m['type'], m['at']; k = r.kind(ty)
        if m['bits'] and not m['first']: return None
        if m['name'] == 'pNext': return f'(F {{ at: {a}, k: Next }})'[1:-1]
        s = lambda x: f'F {{ at: {a}, k: {x} }}'
        if ty.startswith('PFN_') or ty == 'VkAllocationCallbacks': return s('Never')
        if not m['stars']:
            if ty == 'size_t': return s('Size')
            if k == HANDLE: return s(f'Handle({self.handle(ty)})')
            if k == STRUCT: return s(f"Struct({self.index(ty)}, {m['n']})")
            return s(f"Bytes({r.size(ty)[0] * m['n']})")
        if ty == 'char':
            if m['stars'] == 2: return s(f"Strs({at[m['len'].split(',')[0]]['at']})")
            return s('Str')
        if owner == 'VkNativeBufferANDROID' and m['name'] == 'handle': return s('Ptr(E::Bytes(4), One, true)')
        told = (m['optional'][0] == 'true' or (owner, m['name']) in TOLD or m.get('told') or (command and not m['const'] and m['optional'] == ['false', 'true'] and k != STRUCT)
                or (command and m['const'] and ty == 'void' and not m['len'])) and (owner, m['name']) not in UNTOLD
        if m['stars'] > 1 or (ty == 'void' and not m['len']): return s('Never')
        e = 'E::Size' if ty == 'size_t' else f'E::Handle({self.handle(ty)})' if k == HANDLE else f'E::Struct({self.index(ty)})' if k == STRUCT else f"E::Bytes({r.size(ty)[0]})"
        return s(f"Ptr({e}, {self.count(m, at, command)}, {str(bool(told)).lower()})")

    def command(self, name, ref=None):
        ref = ref or name
        if ref in OWN:
            text = OWN[ref]; ret = 'Result' if text.startswith('r ') else 'Void'; ps = []
            for p in text.removeprefix('r ').split(', '):
                ty, n = p.rsplit(' ', 1); l = re.search(r'\[(\w+)\]', ty)
                ps.append(dict(name=n, type=self.r.real(re.match(r'\w+', ty)[0]), stars=ty.count('*'), n=1, bits=0, len=l and l[1], optional=['false'], const='!' not in ty, told='?' in ty))
        else:
            c = self.r.commands[ref]
            if isinstance(c, str): return self.command(name, c)
            t = c.find('proto').findtext('type'); ret = {'void': 'Void', 'VkResult': 'Result'}.get(t, 'Long' if self.r.size(t)[0] == 8 else 'Word')
            ps = [self.r.member(p) for p in c.findall('param') if 'vulkan' in p.get('api', 'vulkan').split(',')]
            for p in ps:
                if p['array']: p['stars'], p['len'], p['fixed'], p['n'] = 1, None, p['n'], 1
        for i, p in enumerate(ps): p['at'] = 8 * i
        at = {p['name']: p for p in ps}; out = 0; fs = []; floats = 0
        for i, p in enumerate(ps):
            if p.get('fixed'): fs.append(f"F {{ at: {8 * i}, k: Ptr(E::Bytes({4 * p['fixed']}), One, false) }}")
            else: fs.append(self.field(ref, p, at, True))
            if p['stars'] and not p['const']: out |= 1 << i
            if p['type'] == 'float' and not p['stars']: floats |= 1 << i
        return name, ret, out, floats, fs

def write(xml, names):
    r = Registry(xml); w = Writer(r); structs, commands = [], []
    for l in open(names):
        l = l.split('#')[0].split()
        if len(l) == 2: commands.append((int(l[0]), l[1]))
        elif l: structs.append(l[0])
    for s in structs: w.index(s)
    cs = [(op, *w.command(n)) for op, n in sorted(commands)]
    print('// Written by vk/gen.py from the Vulkan registry (Khronos, Apache-2.0 OR MIT).\nuse super::wire::{Len::*, What::*, E, F, C, Ret, S};\n')
    print(f"pub const HANDLES: [&str; {len(w.handles)}] = {str(w.handles).replace(chr(39), chr(34))};\n")
    print(f'pub static STRUCTS: [S; {len(w.rows)}] = [')
    for n, size, st, fs in w.rows: print(f"    S {{ name: \"{n}\", size: {size}, tag: {st}, fields: &[{', '.join(fs)}] }},")
    print(f'];\n\npub static COMMANDS: [C; {len(cs)}] = [')
    for op, n, ret, out, fl, fs in cs: print(f"    C {{ op: {op}, name: \"{n}\", ret: Ret::{ret}, out: {out}, floats: {fl}, args: &[{', '.join(fs)}] }},")
    print('];')

if __name__ == '__main__': write(*sys.argv[1:3])
